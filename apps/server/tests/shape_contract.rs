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

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use roostbot_agent::ToolRegistry;
use roostbot_agent::tool::ToolCtx;
use roostbot_api::{AppState, ModelCatalog, router};
use roostbot_core::{ComputerId, Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_exec::SandboxHandle;
use roostbot_finance_tools::{
    GET_DAILY_PRICES_TOOL, GET_MARKET_OVERVIEW_TOOL, GET_QUOTE_TOOL, MarketGateway,
    MarketGatewayError, MarketReply, MarketRequest, MarketToolsDeps, with_market_tools,
};
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
use roostbot_sandbox::{DesktopError, DesktopInput, DesktopRuntime, DesktopStatus};
use roostbot_store::{
    ChartAnnotation, CommentSide, ComputerKind, ComputerStatus, DesktopRole, NewCodeReview,
    NewCodeReviewComment, NewComputer, NewDesktopSession, NewPlugin, NewSubAgent, PluginManifest,
    ResourceTier, SubAgentStatus,
};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;
use uuid::Uuid;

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
        Self::build(None, None)
    }

    /// 配一个假行情上游：`/market-data/*` 走代理层。`market_disabled` 恒为
    /// true，保证没有上游配置时也**不会**去打真实的东方财富。
    fn with_market_base_url(base_url: &str) -> Self {
        Self::build(Some(base_url), None)
    }

    /// 注入桌面运行时。默认 `without_desktop_runtime()`：501 路径不依赖宿主
    /// 环境（CI 上没有 desktop runtime）。
    fn with_desktop_runtime(runtime: Arc<dyn DesktopRuntime>) -> Self {
        Self::build(None, Some(runtime))
    }

    fn build(market_base_url: Option<&str>, desktop: Option<Arc<dyn DesktopRuntime>>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: market_base_url.map(str::to_owned),
            // 契约测试离网：没配上游时 503 market_unconfigured 是确定的，
            // 不能因为宿主能连东方财富就变成 200。
            market_disabled: true,
            data_dir: dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let mut builder =
            AppState::builder(settings, None).with_catalog(Arc::new(ModelCatalog::dev_echo()));
        builder = match desktop {
            Some(runtime) => builder.with_desktop_runtime(runtime),
            None => builder.without_desktop_runtime(),
        };
        let state = builder.build();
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

    /// 建（或取）Home 工作区，返回 id：技能 / MCP / bot / automation 都要归属。
    async fn home_workspace(&self) -> String {
        let home = self.home().await;
        home["workspace_id"]
            .as_str()
            .or_else(|| home["id"].as_str())
            .unwrap_or_else(|| panic!("Home 响应缺 workspace_id: {home}"))
            .to_owned()
    }

    /// Home 工作区整行：要 `owner_id`（= 令牌派生的 user_id）时用它，
    /// 避免在测试里手抄 `user-<token 前 12 字节>` 的派生规则。
    async fn home(&self) -> Value {
        let (status, home) = self.send("POST", "/api/v1/workspaces/home", None).await;
        assert_eq!(status, StatusCode::OK, "建 Home 失败: {home}");
        home
    }

    /// 当前令牌派生的 user_id（Home 的 owner）。
    async fn user_id(&self) -> String {
        let home = self.home().await;
        home["owner_id"]
            .as_str()
            .unwrap_or_else(|| panic!("Home 响应缺 owner_id: {home}"))
            .to_owned()
    }

    /// 种一台 `running` 且有 `provider_ref` 的 Daytona 机器（跳过状态机）。
    ///
    /// 桌面会话 / 截图都要求"在跑 + 有 provider_ref"，否则是 409 invalid_state；
    /// 这里只要形状，不需要真的 provider。
    async fn seed_desktop_computer(&self, owner: &str) -> ComputerId {
        let mut computer = self
            .state
            .stores
            .computers
            .create(NewComputer {
                id: ComputerId::now(),
                user_id: owner.to_owned(),
                kind: ComputerKind::Daytona,
                name: "形状契约桌面".to_owned(),
                description: None,
                resource_tier: ResourceTier::Standard,
                is_always_on: false,
                os_platform: None,
                os_image: None,
                region: None,
                root_dir: "/home/agent".to_owned(),
                provider_config: json!({}),
            })
            .await
            .expect("种桌面机器");
        computer.status = ComputerStatus::Running;
        computer.provider_ref = Some("sb-shape-contract".to_owned());
        self.state
            .stores
            .computers
            .update(&computer)
            .await
            .expect("把机器置为 running");
        computer.id
    }

    /// 种一条桌面会话（直接落库）：历史列表读存储，不需要桌面运行时。
    async fn seed_desktop_session(&self, computer_id: ComputerId, owner: &str) -> Uuid {
        self.state
            .stores
            .desktop
            .create(NewDesktopSession {
                session_id: Uuid::now_v7(),
                computer_id,
                user_id: owner.to_owned(),
                role: DesktopRole::View,
                started_at: "2026-01-01T00:00:00.000Z".to_owned(),
                last_activity_at: "2026-01-01T00:00:00.000Z".to_owned(),
                ticket_hash: "0".repeat(64),
                ticket_expires_at: "2026-01-01T00:01:00.000Z".to_owned(),
            })
            .await
            .expect("种桌面会话")
            .session_id
    }

    /// 种一条 git review + 一条带回复的评论，返回 `(review_id, comment_id)`。
    ///
    /// 不走 `POST /code-reviews`：那条路要求真实 git 仓库、干净 worktree 和
    /// 不同的 base/head；这里只验 GET 的形状。
    async fn seed_review(&self, workspace_id: &str, thread_id: &str, owner: &str) -> (Uuid, Uuid) {
        let workspace_id: WorkspaceId = workspace_id.parse().expect("workspace_id 是 UUID");
        let thread_id: ThreadId = thread_id.parse().expect("thread_id 是 UUID");
        let review = self
            .state
            .stores
            .review
            .create(NewCodeReview {
                id: Uuid::now_v7(),
                workspace_id,
                thread_id,
                bot_id: None,
                repo_path: ".".to_owned(),
                base_ref: "main".to_owned(),
                base_sha: "a".repeat(40),
                head_sha: "b".repeat(40),
                created_by: owner.to_owned(),
            })
            .await
            .expect("种 review");
        let comment = self
            .state
            .stores
            .review
            .add_comment(NewCodeReviewComment {
                id: Uuid::now_v7(),
                review_id: review.id,
                path: "crates/roostbot-api/src/main.rs".to_owned(),
                side: Some(CommentSide::New),
                line: Some(12),
                blob_sha: None,
                body: "这一行有问题".to_owned(),
                author: owner.to_owned(),
            })
            .await
            .expect("种 review 评论");
        self.state
            .stores
            .review
            .add_message(review.id, comment.id, Uuid::now_v7(), owner, "同意")
            .await
            .expect("种 review 回复")
            .expect("评论存在才写回复");
        (review.id, comment.id)
    }

    /// 种一条 `price_line` 图表标注。
    async fn seed_chart_annotation(&self, workspace_id: &str, annotation_id: Uuid) {
        let workspace_id: WorkspaceId = workspace_id.parse().expect("workspace_id 是 UUID");
        let payload_id = annotation_id.to_string();
        self.state
            .stores
            .chart_annotations
            .upsert(ChartAnnotation {
                annotation_id,
                workspace_id,
                chart_id: "GOOGL:1day".to_owned(),
                symbol: "GOOGL".to_owned(),
                timeframe: "1day".to_owned(),
                payload: json!({
                    "annotation_id": payload_id,
                    "symbol": "GOOGL",
                    "timeframe": "1day",
                    "chart_id": "GOOGL:1day",
                    "type": "price_line",
                    "price": 190.5,
                    "label": "支撑",
                    "color": null,
                    "style": "solid",
                }),
                created_at: "2026-01-01T00:00:00.000Z".to_owned(),
                updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
            })
            .await
            .expect("种图表标注");
    }

    /// 直接种一条线程（带/不带父线程）。子代理是"父线程 + 登记行"，
    /// 列表要非空行只能这么造（没有 `POST /subagents`）。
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

    /// 种一个**已结束**的子代理（父线程 + 子线程 + 登记行），返回子线程 id。
    ///
    /// `role` / `status` / `created_at` / `summary` 只有登记行有，所以行级形状
    /// 必须靠它；不走引擎 spawner（这里只测 GET 的形状，不测运行行为）。
    async fn seed_subagent(&self, owner: &str) -> (ThreadId, ThreadId, &'static str) {
        let parent = self.seed_thread(owner, None).await;
        let child = self.seed_thread(owner, Some(parent)).await;
        let name = "sa-shapecontract";
        self.state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name,
                    thread_id: child,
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
        self.state
            .stores
            .subagent
            .finish(name, SubAgentStatus::Completed, Some("结论"))
            .await
            .expect("写终态");
        (parent, child, name)
    }

    /// 往工作区写一个文件（`PUT .../files/write`），返回 200 的响应体。
    async fn write_workspace_file(&self, workspace_id: &str, path: &str, content: &str) -> Value {
        let (status, body) = self
            .send(
                "PUT",
                &format!("/api/v1/workspaces/{workspace_id}/files/write"),
                Some(json!({ "path": path, "content": content })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "写 {path} 失败: {body}");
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
        "skills",
        "knowledge-notes",
        "knowledge-search",
        "knowledge-summary",
        "mcp-servers",
        "plugins",
        "marketplace",
        "memory-user",
        "memo-user",
        "bots",
        "market-bots",
        "market-bot-detail",
        "automations",
        "subagents",
        "users-me",
        "workspace-files",
        "workspace-file-read",
        "commands",
        "artifact",
        "artifact-versions",
        "artifact-comments",
        "artifact-workspace-lookup",
        "artifact-destinations",
        "mcp-workspace-servers",
        "mcp-tools",
        "mcp-import",
        "memo-read",
        "room-detail",
        "desktop_sessions",
        "desktop_session",
        "desktop_error",
        "desktop_provider_error",
        "browser_error",
        "market_snapshot",
        "market_intraday",
        "market_daily",
        "market_detail",
        "market_fund_flow",
        "market_status",
        "market_error",
        "market_quote_artifact",
        "market_stock_prices_artifact",
        "market_overview_artifact",
        "chart_annotations",
        "review_list",
        "review_comment",
        "review_error",
        "mcp_oauth_error",
    ] {
        let document = load_fixture(name);
        assert!(
            document.is_object() || document.is_array(),
            "{name}.json 的 required 必须是对象或数组（裸数组响应就是数组）"
        );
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

// ---------------------------------------------------------------- 形状对齐批次

/// `GET /skills`：前端读 `data.skills`，后端旧键 `items` 必须保留且同值。
#[tokio::test]
async fn skills_response_matches_fixture() {
    let harness = Harness::new();
    let (status, created) = harness
        .send(
            "POST",
            "/api/v1/skills",
            Some(json!({
                "name": "review",
                "description": "代码审查",
                "content": "检查 diff：先看测试。\n",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建技能失败: {created}");

    let (status, body) = harness.send("GET", "/api/v1/skills", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["skills"], body["items"],
        "`skills` 必须与旧键 `items` 同值: {body}"
    );
    // `/skills` 默认还会带上只读的 platform 行（内置技能）；这里只数用户层，
    // 内置层的数量与形状由 `routes::skills::platform_tests` 覆盖。
    let user_rows: Vec<&Value> = body["skills"]
        .as_array()
        .expect("skills 是数组")
        .iter()
        .filter(|row| row["origin"] == "user")
        .collect();
    assert_eq!(user_rows.len(), 1, "{body}");
    let row = user_rows[0];
    assert_eq!(row["origin"], "user", "SkillInfo.origin: {body}");
    assert_eq!(row["tool_count"], 0, "{body}");
    assert_eq!(row["tools"], json!([]), "{body}");
    assert_eq!(row["plugin_id"], Value::Null, "{body}");
    assert_eq!(row["disabled_scope"], Value::Null, "{body}");
    assert_eq!(row["shadows_inherited"], false, "{body}");
    assert_fixture("skills", &body);

    // `include_disabled`：默认只回启用的行，管理视图传 true 才带停用行。
    let (status, _) = harness
        .send(
            "PATCH",
            "/api/v1/skills/review",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, visible) = harness.send("GET", "/api/v1/skills", None).await;
    let visible_user = visible["skills"]
        .as_array()
        .expect("skills 是数组")
        .iter()
        .filter(|row| row["origin"] == "user")
        .count();
    assert_eq!(visible_user, 0, "默认视图必须隐藏停用行: {visible}");
    let (_, all) = harness
        .send("GET", "/api/v1/skills?include_disabled=true", None)
        .await;
    let all_user = all["skills"]
        .as_array()
        .expect("skills 是数组")
        .iter()
        .filter(|row| row["origin"] == "user")
        .count();
    assert_eq!(all_user, 1, "{all}");

    // `all_scopes`：用户级行 + 各工作区的行，每行带自己的 workspace_id。
    let workspace_id = harness.home_workspace().await;
    let (status, ws_skill) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/skills"),
            Some(json!({
                "name": "ws-review",
                "description": "工作区审查",
                "content": "检查 diff\n",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建工作区技能失败: {ws_skill}");
    let (status, scoped) = harness
        .send(
            "GET",
            "/api/v1/skills?include_disabled=true&all_scopes=true",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{scoped}");
    let scoped_rows = scoped["skills"]
        .as_array()
        .expect("skills 是数组")
        .iter()
        .filter(|row| row["origin"] != "platform")
        .count();
    assert_eq!(scoped_rows, 2, "{scoped}");
    let ws_row = scoped["skills"]
        .as_array()
        .expect("skills 是数组")
        .iter()
        .find(|row| row["name"] == "ws-review")
        .unwrap_or_else(|| panic!("all_scopes 必须带上工作区行: {scoped}"));
    assert_eq!(ws_row["origin"], "workspace", "{scoped}");
    assert_eq!(ws_row["workspace_id"], workspace_id, "{scoped}");
}

/// `GET /knowledge/notes`：前端读 `data.notes`，后端旧键 `entries` 保留且同值；
/// 行补 `title` / `updated`（前端 `NoteRow`）。
#[tokio::test]
async fn knowledge_notes_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    harness
        .write_workspace_file(&workspace_id, "knowledge/guide.md", "# 指南\n\n正文\n")
        .await;

    let (status, body) = harness.send("GET", "/api/v1/knowledge/notes", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["notes"], body["entries"],
        "`notes` 必须与旧键 `entries` 同值: {body}"
    );
    assert_eq!(body["notes"].as_array().map(Vec::len), Some(1), "{body}");
    let row = &body["notes"][0];
    assert_eq!(row["title"], json!("指南"), "取第一篇 # 标题: {body}");
    assert!(
        row["updated"]
            .as_str()
            .is_some_and(|time| time.contains('T')),
        "有 mtime 就是 RFC 3339，读不到才是 null: {body}"
    );
    assert_fixture("knowledge-notes", &body);
}

/// `GET /knowledge/notes?folder=&limit=`：前缀过滤 + 截断（都记进 truncated），
/// 以及没有标题的 note 用文件名、空知识库的空数据路径。
#[tokio::test]
async fn knowledge_notes_filter_limit_and_titles() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    for (path, content) in [
        ("knowledge/guide.md", "# 指南\n正文\n"),
        ("knowledge/research/a.md", "没有标题的笔记\n"),
        ("knowledge/research/b.md", "# B 笔记\n正文\n"),
    ] {
        harness
            .write_workspace_file(&workspace_id, path, content)
            .await;
    }

    // 不过滤：三篇笔记都在（目录行也随 entries 保留，与旧键同值），
    // 没有标题的那篇退回文件名（去掉 .md）。
    let (status, body) = harness
        .send("GET", "/api/v1/knowledge/notes?depth=3", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["notes"].as_array().expect("notes");
    assert_eq!(rows.len(), 4, "3 篇笔记 + 1 个目录行: {body}");
    let untitled = rows
        .iter()
        .find(|row| row["path"] == json!("research/a.md"))
        .unwrap_or_else(|| panic!("缺 research/a.md: {body}"));
    assert_eq!(untitled["title"], json!("a"), "没有标题用文件名: {body}");
    assert_eq!(body["truncated"], json!(false), "{body}");

    // folder 前缀过滤：只留 research/ 下的两篇。
    let (status, body) = harness
        .send(
            "GET",
            "/api/v1/knowledge/notes?depth=3&folder=research",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let paths: Vec<&str> = body["notes"]
        .as_array()
        .expect("notes")
        .iter()
        .filter_map(|row| row["path"].as_str())
        .collect();
    assert_eq!(paths, vec!["research/a.md", "research/b.md"], "{body}");
    assert_eq!(body["truncated"], json!(false), "过滤不是截断: {body}");

    // limit 截断：剩一行，truncated=true。
    let (status, body) = harness
        .send("GET", "/api/v1/knowledge/notes?depth=3&limit=1", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["notes"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["truncated"], json!(true), "{body}");

    // folder 越界（`..`）与文件接口同一个 400。
    let (status, _) = harness
        .send("GET", "/api/v1/knowledge/notes?folder=..%2Fetc", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 空数据路径：新用户还没有 knowledge/ 目录。
    let empty = Harness::new();
    let (status, body) = empty.send("GET", "/api/v1/knowledge/notes", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["notes"], json!([]), "{body}");
    assert_fixture("knowledge-notes", &body);
}

/// `GET /knowledge/search`：前端读 `hits`，旧键 `items` 同值；空知识库为空数组。
#[tokio::test]
async fn knowledge_search_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    harness
        .write_workspace_file(&workspace_id, "knowledge/guide.md", "# 指南\n正文\n")
        .await;

    let (status, body) = harness
        .send("GET", "/api/v1/knowledge/search?q=%E6%AD%A3%E6%96%87", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["hits"], body["items"],
        "`hits` 必须与旧键 `items` 同值: {body}"
    );
    assert_eq!(body["hits"].as_array().map(Vec::len), Some(1), "{body}");
    assert_fixture("knowledge-search", &body);

    let empty = Harness::new();
    let (status, body) = empty
        .send("GET", "/api/v1/knowledge/search?q=guide", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"], json!([]), "{body}");
    assert_fixture("knowledge-search", &body);
}

/// `GET /knowledge/summary`：前端读 `{configured,count,folders}`，旧键保留。
#[tokio::test]
async fn knowledge_summary_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    for (path, content) in [
        ("knowledge/guide.md", "# 指南\n正文\n"),
        ("knowledge/research/a.md", "a\n"),
        ("knowledge/research/b.md", "b\n"),
    ] {
        harness
            .write_workspace_file(&workspace_id, path, content)
            .await;
    }

    let (status, body) = harness.send("GET", "/api/v1/knowledge/summary", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], json!(true), "{body}");
    assert_eq!(body["count"], body["note_count"], "count 是别名: {body}");
    assert_eq!(body["count"], json!(3), "{body}");
    assert_eq!(
        body["folders"],
        json!([
            { "name": "(根目录)", "count": 1 },
            { "name": "research", "count": 2 },
        ]),
        "顶层文件夹 + 根目录桶: {body}"
    );
    assert_fixture("knowledge-summary", &body);

    // 空数据路径：没有 knowledge/ 目录 → configured=false，不是 404。
    let empty = Harness::new();
    let (status, body) = empty.send("GET", "/api/v1/knowledge/summary", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], json!(false), "{body}");
    assert_eq!(body["count"], json!(0), "{body}");
    assert_eq!(body["folders"], json!([]), "{body}");
}

/// `GET /mcp/servers`：从裸数组改成 `{servers, max_servers}`（前端 CatalogServerList）。
#[tokio::test]
async fn mcp_servers_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, created) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/mcp/servers"),
            Some(json!({ "name": "github", "transport": "stdio", "command": "npx" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建 MCP server 失败: {created}");

    let (status, body) = harness.send("GET", "/api/v1/mcp/servers", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.is_object(), "汇总必须是对象，不再是裸数组: {body}");
    assert_eq!(
        body["servers"].as_array().map(Vec::len),
        Some(1),
        "必须列出刚建的 server: {body}"
    );
    assert_eq!(body["max_servers"], 20, "新增按钮的上限：{body}");
    assert_fixture("mcp-servers", &body);
}

/// `GET /plugins`：补 `max_plugins` / `remaining_slots`，旧键 `next_cursor` 不删。
#[tokio::test]
async fn plugins_response_matches_fixture() {
    let harness = Harness::new();
    let manifest = PluginManifest::parse(&json!({
        "name": "market-brief",
        "version": "1.2.0",
        "description": "每日行情简报",
    }))
    .expect("合法 plugin.json");
    let user_id = harness.user_id().await;
    harness
        .state
        .stores
        .plugins
        .create_plugin(NewPlugin {
            user_id,
            workspace_id: None,
            manifest,
            mcp_document: None,
            readme: Some("# Market Brief".to_owned()),
            components: Vec::new(),
            source_ref: None,
            content_hash: String::new(),
            enabled: true,
            ..Default::default()
        })
        .await
        .expect("种一个已安装插件");

    let (status, body) = harness.send("GET", "/api/v1/plugins", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["max_plugins"], 64, "{body}");
    assert_eq!(body["remaining_slots"], 63, "{body}");
    assert!(
        body.get("next_cursor").is_some(),
        "旧键 next_cursor 不能删: {body}"
    );
    assert_eq!(body["plugins"].as_array().map(Vec::len), Some(1), "{body}");
    assert_fixture("plugins", &body);
}

/// `GET /marketplace`：issue #34 改为编进二进制的 10 个插件包。
///
/// 前端读 `entries`（旧 `plugins` 键已废弃）；`source` 从 static 改为 bundled。
#[tokio::test]
async fn marketplace_response_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/marketplace", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], true, "{body}");
    assert_eq!(body["source"], "bundled", "{body}");
    assert!(
        body.get("plugins").is_none(),
        "前端读 entries；旧 plugins 键已废弃: {body}"
    );
    assert_eq!(
        body["entries"].as_array().map(Vec::len),
        Some(10),
        "10 个包必须全部出现: {body}"
    );
    let names: Vec<&str> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    for expected in [
        "a-share",
        "alternative-data",
        "langalpha-deliverables",
        "langalpha-market-data",
        "langalpha-research",
        "langalpha-service",
        "sec-filings",
        "trading-desk",
        "yfinance",
        "quant-mcp",
    ] {
        assert!(names.contains(&expected), "缺 {expected}: {names:?}");
    }
    assert_fixture("marketplace", &body);
}

/// `GET /memory/user`：补 `tier`，条目补 `key`/`created_at`/`modified_at`。
#[tokio::test]
async fn memory_user_response_matches_fixture() {
    let harness = Harness::new();
    let root = harness
        .state
        .stores
        .memory
        .user_root(&harness.user_id().await);
    std::fs::create_dir_all(&root).expect("建用户记忆目录");
    std::fs::write(root.join("prefs.md"), "hello\n").expect("写记忆条目");

    let (status, body) = harness.send("GET", "/api/v1/memory/user", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tier"], "user", "前端 MemoryListResponse.tier: {body}");
    assert_eq!(
        body["entries"][0]["key"], "prefs.md",
        "前端 MemoryEntry.key: {body}"
    );
    assert_fixture("memory-user", &body);
}

/// `GET /memo/user`：条目补前端 `MemoEntry` 的别名（key=path、mime 推导等）；
/// `GET /memo/user/read`：补 `key/original_filename/mime_type/encoding/...`。
#[tokio::test]
async fn memo_user_response_matches_fixture() {
    let harness = Harness::new();
    let (status, written) = harness
        .send(
            "PUT",
            "/api/v1/memo/user/write",
            Some(json!({ "path": "report.md", "content": "资料" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "写 memo 失败: {written}");

    let (status, body) = harness.send("GET", "/api/v1/memo/user", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entries"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["truncated"], false, "{body}");
    let entry = &body["entries"][0];
    assert_eq!(
        entry["key"], "report.md",
        "MemoEntry.key 必须是 path: {body}"
    );
    assert_eq!(entry["original_filename"], "report.md", "{body}");
    assert_eq!(entry["mime_type"], "text/markdown", "{body}");
    assert_eq!(entry["size_bytes"], 6, "{body}");
    assert_fixture("memo-user", &body);

    let (status, read) = harness
        .send("GET", "/api/v1/memo/user/read?path=report.md", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["key"], "report.md", "{read}");
    assert_eq!(read["content"], "资料", "{read}");
    assert_eq!(read["encoding"], "utf-8", "{read}");
    assert_fixture("memo-read", &read);

    // `?key=`（前端 readUserMemo 的写法）是 `?path=` 的别名。
    let (status, by_key) = harness
        .send("GET", "/api/v1/memo/user/read?key=report.md", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{by_key}");
    assert_eq!(by_key["content"], "资料", "{by_key}");

    // 空数据路径：空目录列空数组，不编条目。
    let empty = Harness::new();
    let (status, body) = empty.send("GET", "/api/v1/memo/user", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entries"], json!([]), "{body}");
}

/// `GET /bots`：`{bots, max_bots}` 与 BotInfo 行字段（本批审计未发现差）。
#[tokio::test]
async fn bots_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, created) = harness
        .send(
            "POST",
            "/api/v1/bots",
            Some(json!({ "workspace_id": workspace_id, "name": "分析师" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建 bot 失败: {created}");

    let (status, body) = harness.send("GET", "/api/v1/bots", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bots"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["max_bots"], 20, "{body}");
    assert_fixture("bots", &body);
}

/// `GET /market/bots`：内置目录的网格卡片 + 分类 chip。
///
/// 这是**离网**的：目录用 `include_str!` 编进二进制，没有
/// `ROOSTBOT_MARKET_BASE_URL` 也返回 200（不再 503）。
#[tokio::test]
async fn market_bots_response_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/market/bots", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["bots"].as_array().map(Vec::len), Some(71), "{body}");
    assert_eq!(
        body["categories"].as_array().map(Vec::len),
        Some(6),
        "{body}"
    );
    let card = &body["bots"][0];
    assert!(card.get("persona").is_none(), "列表不能带 persona: {body}");
    assert_fixture("market-bots", &body);

    // 过滤走同一份目录：q 命中 name/summary/tags，category 精确匹配。
    let (status, filtered) = harness
        .send(
            "GET",
            "/api/v1/market/bots?q=A%E8%82%A1&category=research",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert!(
        filtered["bots"]
            .as_array()
            .is_some_and(|bots| !bots.is_empty()),
        "{filtered}"
    );
    assert!(
        filtered["bots"]
            .as_array()
            .expect("bots")
            .iter()
            .all(|bot| bot["category"] == "research")
    );
}

/// `GET /market/bots/{slug}`：persona / tools / skills 与当前用户的安装位置。
#[tokio::test]
async fn market_bot_detail_response_matches_fixture() {
    let harness = Harness::new();
    // Home 不能装：先建一间普通工作区。
    let (status, workspace) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            Some(json!({ "name": "研究" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
    let workspace_id = workspace["workspace_id"]
        .as_str()
        .expect("工作区响应必须带 workspace_id");
    let (status, installed) = harness
        .send(
            "POST",
            "/api/v1/market/bots/a-share-researcher/install",
            Some(json!({ "workspace_id": workspace_id })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "安装失败: {installed}");

    let (status, body) = harness
        .send("GET", "/api/v1/market/bots/a-share-researcher", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body["persona"].as_str().expect("persona").is_empty());
    assert_eq!(body["installs"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["installs"][0]["workspace_id"], workspace_id);
    assert_fixture("market-bot-detail", &body);

    // 未知 slug 是 404，不是空详情。
    let (status, missing) = harness
        .send("GET", "/api/v1/market/bots/no-such-bot", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
}

/// `GET /automations`：`{automations, total}` 与 Automation 行字段。
#[tokio::test]
async fn automations_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, created) = harness
        .send(
            "POST",
            "/api/v1/automations",
            Some(json!({
                "name": "每日复盘",
                "description": "每天九点总结",
                "trigger_type": "cron",
                "cron_expression": "0 9 * * *",
                "timezone": "UTC",
                "instruction": "总结一下",
                "workspace_id": workspace_id,
                "thread_strategy": "new",
                "max_failures": 3,
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建 automation 失败: {created}");

    let (status, body) = harness.send("GET", "/api/v1/automations", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["automations"].as_array().map(Vec::len),
        Some(1),
        "{body}"
    );
    assert_eq!(body["total"], 1, "{body}");
    assert_fixture("automations", &body);
}

/// `GET /subagents` 是模版目录：新库也有 builtin 行（不是空数组）。
#[tokio::test]
async fn subagents_builtin_list_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/subagents", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["subagents"].as_array().expect("subagents 是数组");
    assert_eq!(
        rows.len(),
        roostbot_api::subagent_roles::all().len(),
        "builtin 目录里的每个角色都应出现: {body}"
    );
    for row in rows {
        assert_eq!(row["kind"], json!("base"));
        assert_eq!(row["source"], json!("builtin"));
        assert_eq!(row["edited"], json!(false));
        assert!(row["base"].is_object(), "base 自己的值用于重置");
    }
    assert_fixture("subagents", &body);
}

/// `GET /subagents` 的**用户行**：custom 与 child thread 的关系。
///
/// child thread 只是执行实例，不能出现在模版目录里；用户新建的 custom 行
/// 必须出现，且 `description` / `instructions` 是字符串。
#[tokio::test]
async fn subagents_response_matches_fixture() {
    let harness = Harness::new();
    let owner = harness.user_id().await;
    let (_parent, child, _name) = harness.seed_subagent(&owner).await;

    let (status, created) = harness
        .send(
            "PUT",
            "/api/v1/subagents/shape-custom",
            Some(json!({
                "version": null,
                "fields": {
                    "description": "形状测试",
                    "instructions": "只做只读研究",
                    "tools": ["web"],
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");

    let (status, body) = harness.send("GET", "/api/v1/subagents", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["subagents"].as_array().expect("subagents 是数组");
    assert_eq!(
        rows.len(),
        roostbot_api::subagent_roles::all().len() + 1,
        "builtin + 一个 custom: {body}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| row["name"] == json!(child.to_string())),
        "child thread 不能出现在模版目录: {body}"
    );
    let row = rows
        .iter()
        .find(|row| row["name"] == json!("shape-custom"))
        .unwrap_or_else(|| panic!("缺少 custom 行: {body}"));
    assert_eq!(row["kind"], json!("custom"));
    assert_eq!(row["source"], json!("custom"));
    assert_eq!(row["description"], json!("形状测试"));
    assert_eq!(row["instructions"], json!("只做只读研究"));
    assert_eq!(row["base"], Value::Null);
    assert_eq!(row["problems"], json!([]));
    assert_eq!(row["file"], Value::Null);
    // builtin base 仍然可以按名字取到。
    let (status, _) = harness
        .send("GET", "/api/v1/subagents/research", None)
        .await;
    assert_eq!(status, StatusCode::OK, "builtin 模版可寻址");
    assert_fixture("subagents", &body);
}

/// `GET /users/me` 的**空数据路径**：新用户没有 key / OAuth / 偏好，
/// 派生的布尔与 locale 都要落在诚实默认值上。
#[tokio::test]
async fn users_me_response_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness.send("GET", "/api/v1/users/me", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["access_tier"].is_number(), "{body}");
    assert!(body["deployment_serves"].is_boolean(), "{body}");
    assert_eq!(body["email"], Value::Null, "没有邮箱来源就是 null: {body}");
    assert_eq!(body["locale"], json!("en"), "缺省语言: {body}");
    assert_eq!(body["has_api_key"], json!(false), "{body}");
    assert_eq!(body["has_oauth_token"], json!(false), "{body}");
    assert_eq!(body["onboarding_completed"], json!(false), "{body}");
    assert_fixture("users-me", &body);
}

/// `GET /users/me` 的派生字段：别名、locale/timezone、key 与 onboarding 的判定。
///
/// 三条写入路径各来一次：资料（display_name）、偏好（locale/timezone/onboarding）、
/// BYOK key。然后一次读取就看到它们对 User 的影响。
#[tokio::test]
async fn users_me_derives_dsalpha_fields() {
    let harness = Harness::new();

    let (status, body) = harness
        .send(
            "PUT",
            "/api/v1/users/me",
            Some(json!({ "display_name": "形状契约用户" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = harness
        .send(
            "PUT",
            "/api/v1/users/me/preferences",
            Some(json!({
                "other_preference": {
                    "locale": "zh-CN",
                    "timezone": "Asia/Shanghai",
                    "onboarding": { "gettingStartedDoneAt": { "welcome": "2026-01-01T00:00:00Z" } }
                }
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = harness
        .send(
            "PUT",
            "/api/v1/users/me/api-keys",
            Some(json!({ "provider": "openai", "key": "sk-shape-contract" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = harness.send("GET", "/api/v1/users/me", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], body["id"], "user_id 是 id 的别名: {body}");
    assert_eq!(
        body["name"], body["display_name"],
        "name 是 display_name 的别名: {body}"
    );
    assert_eq!(body["name"], json!("形状契约用户"));
    assert_eq!(body["locale"], json!("zh-CN"), "{body}");
    assert_eq!(body["timezone"], json!("Asia/Shanghai"), "{body}");
    assert_eq!(body["has_api_key"], json!(true), "{body}");
    assert_eq!(body["personalization_completed"], json!(true), "{body}");
    assert_eq!(body["onboarding_completed"], json!(true), "{body}");
    assert_eq!(
        body["email"],
        Value::Null,
        "本次只写了 locale/timezone，没写 email，回显 null（不编造）: {body}"
    );
    // 整个响应仍满足前端 User 形状。
    assert_fixture("users-me", &body);
}

// ---------------------------------------------------------------- files

/// `GET /workspaces/{id}/files`：前端要的 `files: string[]` 是**工作区相对的扁平
/// 文件路径**，与 `entries` 同源（只取文件）；列子目录时要补上目录前缀。
#[tokio::test]
async fn workspace_files_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    harness
        .write_workspace_file(&workspace_id, "report.md", "# 报告\n正文\n")
        .await;
    harness
        .write_workspace_file(&workspace_id, "docs/notes.md", "notes\n")
        .await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files?path=.&depth=2"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace_id"], json!(workspace_id));
    let files = body["files"]
        .as_array()
        .unwrap_or_else(|| panic!("files 必须是数组: {body}"));
    assert!(
        files.contains(&json!("report.md")),
        "根目录文件要在 files 里: {body}"
    );
    assert!(
        files.contains(&json!("docs/notes.md")),
        "递归文件要用工作区相对路径: {body}"
    );
    assert!(
        !files.contains(&json!("docs")),
        "目录不能进 files（前端 buildFileTree 只吃文件路径）: {body}"
    );
    assert_eq!(
        files.len(),
        body["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter(|entry| entry["kind"] == json!("file"))
            .count(),
        "files 与 entries 的文件条目同源: {body}"
    );
    assert_fixture("workspace-files", &body);

    // 列子目录：entries 相对该目录，files 仍相对工作区根（可直接喂文件树）。
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files?path=docs"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["files"],
        json!(["docs/notes.md"]),
        "列 docs 时 files 要带 docs/ 前缀: {body}"
    );

    // 空数据路径：新工作区**自己的**文件为空，但 `.agents/**` 是虚拟挂载点
    // （平台技能、用户 profile 等）。#249 起 `GET /files` 默认递归列举，挂载点
    // 里的文件也会按路径出现在 `files` 里——断言只要求没有非 `.agents` 的项。
    let empty = Harness::new();
    let empty_workspace = empty.home_workspace().await;
    let (status, body) = empty
        .send(
            "GET",
            &format!("/api/v1/workspaces/{empty_workspace}/files"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["files"]
            .as_array()
            .expect("files 必须是数组")
            .iter()
            .all(|file| file
                .as_str()
                .is_some_and(|path| path.starts_with(".agents/"))),
        "新工作区只应有 `.agents/**` 挂载点文件: {body}"
    );
    assert_fixture("workspace-files", &body);
}

/// `GET /workspaces/{id}/files/read`：补 `workspace_id` 与按扩展名推导的 `mime`。
#[tokio::test]
async fn workspace_file_read_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    harness
        .write_workspace_file(&workspace_id, "report.md", "# 报告\n正文\n")
        .await;
    harness
        .write_workspace_file(&workspace_id, "data/blob.zzz", "不是已知扩展名\n")
        .await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=report.md"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace_id"], json!(workspace_id));
    assert_eq!(body["content"], json!("# 报告\n正文\n"));
    assert_eq!(
        body["mime"],
        json!("text/markdown; charset=utf-8"),
        "按扩展名推导: {body}"
    );
    assert_fixture("workspace-file-read", &body);

    // 未知扩展名：诚实 application/octet-stream，不嗅探、不猜。
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=data/blob.zzz"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mime"], json!("application/octet-stream"), "{body}");

    // 归属/404 语义不变：不存在的文件仍是 404。
    let (status, _) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/files/read?path=missing.md"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// `GET /threads/{id}/commands`：`{thread_id, commands}`（审计未发现差）。
#[tokio::test]
async fn commands_response_matches_fixture() {
    let harness = Harness::new();
    let created = harness.create_thread().await;
    let thread_id = created["thread_id"]
        .as_str()
        .expect("201 响应必须带 thread_id");
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/threads/{thread_id}/commands"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["thread_id"], thread_id, "{body}");
    assert_eq!(body["commands"].as_array().map(Vec::len), Some(0), "{body}");
    assert_fixture("commands", &body);
}

// ---------------------------------------------------------------- 形状对齐批次 P2b

/// `GET /artifacts/{id}`：`artifact_id` 别名与 `id` 同值；`code`/`url` 键必须在。
/// `GET /workspaces/{id}/artifacts?path=`：前端读 `{artifact}`（查不到 = null）。
/// `GET .../versions` / `.../comments`：裸数组 -> `{versions}` / `{comments}`。
#[tokio::test]
async fn artifacts_responses_match_fixtures() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, written) = harness
        .send(
            "PUT",
            &format!("/api/v1/workspaces/{workspace_id}/files/write"),
            Some(json!({ "path": "reports/a.md", "content": "# hello" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "写制品源文件失败: {written}");

    let (status, published) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts"),
            Some(json!({ "path": "reports/a.md", "title": "报告" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "发布工作区制品失败: {published}"
    );
    let artifact_id = published["artifact_id"]
        .as_str()
        .expect("发布响应必须带前端读的 artifact_id");
    assert_eq!(
        published["id"], published["artifact_id"],
        "`artifact_id` 必须与旧键 `id` 同值: {published}"
    );

    let (status, body) = harness
        .send("GET", &format!("/api/v1/artifacts/{artifact_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.get("code").is_some(),
        "code 键必须在（可为 null）: {body}"
    );
    assert!(
        body.get("url").is_some(),
        "url 键必须在（可为 null）: {body}"
    );
    assert_fixture("artifact", &body);

    // 工作区查找：带 path = `{artifact}` 信封；查不到 = artifact: null。
    let (status, lookup) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts?path=reports/a.md"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{lookup}");
    assert_eq!(lookup["artifact"]["artifact_id"], artifact_id, "{lookup}");
    assert_fixture("artifact-workspace-lookup", &lookup);

    let (status, missing) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/artifacts?path=reports/missing.md"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{missing}");
    assert!(
        missing["artifact"].is_null(),
        "没记录的文件必须回 artifact: null: {missing}"
    );

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/versions"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.is_object(), "版本列表必须是对象信封: {body}");
    assert_eq!(body["versions"].as_array().map(Vec::len), Some(1), "{body}");
    assert_fixture("artifact-versions", &body);

    // issue #239：目标解析不再恒空。这条制品没有 binding / creator / beside，
    // 所以 configured=false、default.rule=new，但全部键必须在。
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/destinations"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["configured"], false, "{body}");
    assert_eq!(body["default"]["rule"], "new", "{body}");
    assert_eq!(
        body["default"]["workspace_id"],
        workspace_id.as_str(),
        "没有目标时新建位置 = 制品工作区: {body}"
    );
    assert_fixture("artifact-destinations", &body);

    let (status, created) = harness
        .send(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/comments"),
            Some(json!({ "body": "这一段要改" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建评论失败: {created}");

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/comments"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.is_object(), "评论列表必须是对象信封: {body}");
    assert_eq!(body["comments"].as_array().map(Vec::len), Some(1), "{body}");
    assert_fixture("artifact-comments", &body);
}

/// `GET /mcp/servers` 的行补 CatalogServer 字段；`GET /workspaces/{id}/mcp/servers`
/// 从裸数组改成 `{servers, max_servers}`；`GET .../tools` 补
/// `server_name`/`order_modes`/`discovered_at`；import 从裸数组改成
/// `{results, created, secrets_created, config_version}`。
#[tokio::test]
async fn mcp_catalog_and_import_shapes_match_fixtures() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, created) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace_id}/mcp/servers"),
            Some(json!({ "name": "github", "transport": "stdio", "command": "npx" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建 MCP server 失败: {created}");

    // 用户级 catalog：行上有前端 CatalogServer 的字段。
    let (status, catalog) = harness.send("GET", "/api/v1/mcp/servers", None).await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    let row = &catalog["servers"][0];
    assert_eq!(row["name"], "github", "{catalog}");
    for key in [
        "command",
        "args",
        "url",
        "env_refs",
        "header_refs",
        "description",
        "instruction",
        "tool_exposure_mode",
        "created_at",
        "updated_at",
    ] {
        assert!(row.get(key).is_some(), "CatalogServer 缺 {key}: {catalog}");
    }
    assert_eq!(row["command"], "npx", "{catalog}");
    assert_eq!(row["args"], json!([]), "{catalog}");
    assert_fixture("mcp-servers", &catalog);

    // 工作区级列表：对象信封。
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/mcp/servers"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.is_object(), "工作区 MCP 列表必须是对象: {body}");
    assert_eq!(body["servers"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["max_servers"], 20, "{body}");
    assert_fixture("mcp-workspace-servers", &body);

    // 工具快照：即使没发现过，三个新键也必须在（空值不编）。
    let (status, tools) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/mcp/servers/github/tools"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tools}");
    assert_eq!(tools["server_name"], "github", "{tools}");
    assert_eq!(tools["order_modes"], json!([]), "{tools}");
    assert_eq!(tools["discovered_at"], tools["synced_at"], "{tools}");
    assert_fixture("mcp-tools", &tools);

    // 用户级 import：`{results, created, secrets_created, config_version}`。
    let (status, imported) = harness
        .send(
            "POST",
            "/api/v1/mcp/servers/import",
            Some(json!([{ "name": "gamma", "transport": "stdio", "command": "npx" }])),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "import 失败: {imported}");
    assert!(imported.is_object(), "import 响应必须是对象: {imported}");
    assert_eq!(imported["created"], 1, "{imported}");
    assert_eq!(imported["secrets_created"], json!([]), "{imported}");
    assert_eq!(imported["config_version"], 0, "{imported}");
    assert_eq!(
        imported["results"].as_array().map(Vec::len),
        Some(1),
        "{imported}"
    );
    assert_fixture("mcp-import", &imported);

    // 空 import 的空数据路径：计数 0、空数组，不编造结果行。
    let (status, empty) = harness
        .send("POST", "/api/v1/mcp/servers/import", Some(json!([])))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{empty}");
    assert_eq!(empty["results"], json!([]), "{empty}");
    assert_eq!(empty["created"], 0, "{empty}");
}

/// `GET /rooms/{id}`：房间补 `responder`，成员补 `room_role` / `avatar`。
/// 没有数据源的字段是 `null`（avatar 取 `bots.avatar`，新 bot 没配就是 null）。
#[tokio::test]
async fn room_detail_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let (status, bot) = harness
        .send(
            "POST",
            "/api/v1/bots",
            Some(json!({ "workspace_id": workspace_id, "name": "调度" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建 bot 失败: {bot}");
    let bot_id = bot["bot_id"].as_str().expect("bot 响应必须带 bot_id");

    let (status, room) = harness
        .send(
            "POST",
            "/api/v1/rooms",
            Some(json!({ "name": "形状契约房间", "member_bot_ids": [bot_id] })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "建房间失败: {room}");
    let room_id = room["room_id"].as_str().expect("房间响应必须带 room_id");

    let (status, body) = harness
        .send("GET", &format!("/api/v1/rooms/{room_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.get("responder").is_some(),
        "房间必须带 responder 键: {body}"
    );
    assert!(body["members"].is_array(), "{body}");
    let member = &body["members"][0];
    assert!(
        member.get("room_role").is_some(),
        "成员必须带 room_role 键: {body}"
    );
    assert!(
        member.get("avatar").is_some(),
        "成员必须带 avatar 键: {body}"
    );
    assert_fixture("room-detail", &body);
}

// ---------------------------------------------------------------- 桌面 / 浏览器

/// 假桌面运行时：会话成功路径要 `start` 成功；`screenshot_fails` 时截图回
/// `Failed`，控制面翻成 503 `provider_unavailable`。
struct FakeDesktop {
    screenshot_fails: bool,
}

#[async_trait]
impl DesktopRuntime for FakeDesktop {
    async fn start(&self, _handle: &SandboxHandle) -> Result<(), DesktopError> {
        Ok(())
    }

    async fn status(&self, _handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        Ok(DesktopStatus::inactive())
    }

    async fn screenshot(&self, _handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        if self.screenshot_fails {
            return Err(DesktopError::Failed("fake: 截图失败".to_owned()));
        }
        // 合法 PNG 头（WS 帧流要从 IHDR 读宽高才发帧；纯 8 字节魔数会被丢弃）。
        Ok(tiny_png(640, 480))
    }

    /// 契约测试不断言注入内容；WS 输入有独立的集成测试。
    async fn input(
        &self,
        _handle: &SandboxHandle,
        _input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        Ok(())
    }
}

/// `GET .../desktop/sessions`：裸数组 + `DesktopSessionSummary` 行。
#[tokio::test]
async fn desktop_sessions_response_matches_fixture() {
    let harness = Harness::new();
    let owner = harness.user_id().await;
    let computer_id = harness.seed_desktop_computer(&owner).await;
    harness.seed_desktop_session(computer_id, &owner).await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/{computer_id}/desktop/sessions"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body[0]["role"], json!("view"), "{body}");
    assert_eq!(body[0]["ended_at"], Value::Null, "{body}");
    assert_fixture("desktop_sessions", &body);
}

/// `POST .../desktop/session`：`DesktopSession` 的 5 个键（transport=screenshot、
/// ws_url 是相对路径，前端自己换 ws/wss）。
#[tokio::test]
async fn desktop_session_response_matches_fixture() {
    let harness = Harness::with_desktop_runtime(Arc::new(FakeDesktop {
        screenshot_fails: false,
    }));
    let owner = harness.user_id().await;
    let computer_id = harness.seed_desktop_computer(&owner).await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{computer_id}/desktop/session"),
            Some(json!({ "role": "view" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], json!("view"), "{body}");
    assert_eq!(
        body["transport"],
        json!("screenshot"),
        "本批只有截图: {body}"
    );
    assert_eq!(
        body["ws_url"],
        json!(format!("/ws/v1/computers/{computer_id}/desktop")),
        "ws_url 是相对路径，前端自己换 ws/wss: {body}"
    );
    assert!(
        body["ticket"]
            .as_str()
            .is_some_and(|ticket| !ticket.is_empty()),
        "ticket 是 base64url 原文: {body}"
    );
    assert_fixture("desktop_session", &body);
}

/// 640x480 的 PNG 头（只写到 IHDR；帧流只解析尺寸，像素不是契约测试关心的事）。
fn tiny_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
    bytes
}

/// 从 WS 里读一条指定 `type` 的 JSON 文本帧（跳过交错到达的其他帧）。
async fn next_ws_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected: &str,
) -> Value {
    for _ in 0..20 {
        let message = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .expect("WS 读超时")
            .expect("WS 已关闭")
            .expect("WS 读错误");
        if let Message::Text(text) = message {
            let value: Value = serde_json::from_str(text.as_str()).expect("WS JSON");
            if value["type"] == json!(expected) {
                return value;
            }
        }
    }
    panic!("没有等到 {expected} 帧");
}

/// `GET /ws/v1/computers/{id}/desktop`：WS 握手**不带** `Authorization`
/// （浏览器的 `WebSocket` 不能设请求头），ticket 走 `Sec-WebSocket-Protocol`。
///
/// 契约：坏 ticket 在**升级前** 401；有效 ticket 先 `ready` 再首帧（宽高来自
/// PNG 的 IHDR）；断开后会话以 `end_reason="disconnected"` 结束，control 恢复。
#[tokio::test]
async fn desktop_ws_handshake_uses_the_ticket_and_cleans_up_on_close() {
    let harness = Harness::with_desktop_runtime(Arc::new(FakeDesktop {
        screenshot_fails: false,
    }));
    let owner = harness.user_id().await;
    let computer_id = harness.seed_desktop_computer(&owner).await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{computer_id}/desktop/session"),
            Some(json!({ "role": "control" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ticket = body["ticket"].as_str().expect("ticket").to_owned();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定回环端口");
    let addr = listener.local_addr().expect("取端口");
    let app = harness.app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let url = format!("ws://{addr}/ws/v1/computers/{computer_id}/desktop");

    // 1) 没有 ticket：升级前 401（不是 101 之后再关）。
    let error = tokio_tungstenite::connect_async(&url).await.unwrap_err();
    match error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        other => panic!("缺 ticket 必须是 401，实际 {other:?}"),
    }

    // 2) 有效 ticket：服务端回选协议名；不带 Authorization 也能升级。
    let mut request = url.as_str().into_client_request().expect("WS URL");
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        format!("dsalpha.desktop, {ticket}")
            .parse()
            .expect("协议头"),
    );
    let (mut socket, response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("握手");
    assert_eq!(
        response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|value| value.to_str().ok()),
        Some("dsalpha.desktop"),
        "只回选协议名，不回显 ticket"
    );
    let ready = next_ws_json(&mut socket, "ready").await;
    assert_eq!(ready["role"], json!("control"), "{ready}");
    assert_eq!(ready["fps"], json!(2), "{ready}");
    let frame = next_ws_json(&mut socket, "frame").await;
    assert_eq!(frame["width"], json!(640), "{frame}");
    assert_eq!(frame["height"], json!(480), "{frame}");
    assert!(
        frame["png_b64"].as_str().is_some_and(|raw| !raw.is_empty()),
        "首帧必须带 PNG: {frame}"
    );

    // 3) 断开 → 会话落 disconnected。
    drop(socket);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (status, sessions) = harness
            .send(
                "GET",
                &format!("/api/v1/computers/{computer_id}/desktop/sessions"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{sessions}");
        if sessions[0]["end_reason"] == json!("disconnected") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "WS 断开后没有落 disconnected: {sessions}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.abort();
}

/// 没有桌面运行时：会话 / takeover / 截图一律 501 `desktop_unavailable`。
#[tokio::test]
async fn desktop_without_runtime_is_501_with_fixture() {
    let harness = Harness::new();
    let owner = harness.user_id().await;
    let computer_id = harness.seed_desktop_computer(&owner).await;
    let base = format!("/api/v1/computers/{computer_id}/desktop");

    for (method, uri, request) in [
        (
            "POST",
            format!("{base}/session"),
            Some(json!({ "role": "view" })),
        ),
        ("POST", format!("{base}/takeover"), None),
        ("POST", format!("{base}/screenshot"), None),
    ] {
        let (status, body) = harness.send(method, &uri, request).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}: {body}");
        assert_eq!(
            body["detail"]["code"],
            json!("desktop_unavailable"),
            "{uri}: {body}"
        );
        assert_fixture("desktop_error", &body);
    }
}

/// 运行时在、provider 失败：503 `provider_unavailable`（不是 501，也不是假图片）。
#[tokio::test]
async fn desktop_screenshot_provider_failure_is_503_with_fixture() {
    let harness = Harness::with_desktop_runtime(Arc::new(FakeDesktop {
        screenshot_fails: true,
    }));
    let owner = harness.user_id().await;
    let computer_id = harness.seed_desktop_computer(&owner).await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{computer_id}/desktop/screenshot"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["detail"]["code"],
        json!("provider_unavailable"),
        "{body}"
    );
    // `DesktopError::Failed` 走通用映射，不带 computer_id（只有空帧 / 拿到机器 id
    // 的路径才带）；前端只读 code，这里不锁 computer_id，避免把可选字段变成硬契约。
    assert_fixture("desktop_provider_error", &body);
}

/// `POST .../browser-quality` 仍是浏览器批次的 501 `desktop_unsupported`。
#[tokio::test]
async fn browser_quality_is_501_with_fixture() {
    let harness = Harness::new();
    let computer_id = ComputerId::now();
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{computer_id}/browser-quality"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(
        body["detail"]["code"],
        json!("desktop_unsupported"),
        "{body}"
    );
    assert_fixture("browser_error", &body);
}

// ---------------------------------------------------------------- 行情

/// 假行情上游：所有路径都回同一个 JSON（每个测试只验一个端点）。
struct FakeMarketUpstream {
    base_url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeMarketUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_market_upstream(payload: Value) -> FakeMarketUpstream {
    let app = Router::new().fallback(move || {
        let payload = payload.clone();
        async move { Json(payload) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假行情上游");
    let addr = listener.local_addr().expect("读假行情上游地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假行情上游启动");
    });
    FakeMarketUpstream {
        base_url: format!("http://{addr}"),
        task,
    }
}

/// 单标的快照：对象摊平 + 信封。
#[tokio::test]
async fn market_snapshot_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "symbol": "AAPL",
        "name": "Apple Inc.",
        "price": 190.5,
        "change": 1.2,
        "change_percent": 0.63,
        "previous_close": 189.3,
        "open": 189.8,
        "high": 191.0,
        "low": 189.0,
        "volume": 12_345_678,
        "currency": "USD",
        "asset_class": "equity",
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send("GET", "/api/v1/market-data/snapshots/stocks/AAPL", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], json!("upstream"), "{body}");
    assert_eq!(body["stale"], json!(false), "{body}");
    assert_fixture("market_snapshot", &body);
}

/// 分时：`data` 是 K 线数组，前端 rowsToChartBars 读 time/open/high/low/close/volume。
#[tokio::test]
async fn market_intraday_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "symbol": "AAPL",
        "name": "Apple Inc.",
        "currency": "USD",
        "timezone": "America/New_York",
        "price_treatment": "raw",
        "count": 1,
        "data": [{
            "time": 1_735_689_600_000_i64,
            "open": 189.8,
            "high": 191.0,
            "low": 189.0,
            "close": 190.5,
            "volume": 12_345_678,
        }],
        "cache": {
            "watermark": 1_735_689_600_000_i64,
            "complete": true,
            "market_phase": "regular",
        },
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send(
            "GET",
            "/api/v1/market-data/intraday/stocks/AAPL?interval=1min",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["source"], json!("upstream"), "{body}");
    assert_fixture("market_intraday", &body);
}

/// 日线：与分时同一信封 / 行形状（1day 走这条路径）。
#[tokio::test]
async fn market_daily_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "symbol": "AAPL",
        "name": "Apple Inc.",
        "currency": "USD",
        "timezone": "America/New_York",
        "price_treatment": "raw",
        "count": 1,
        "data": [{
            "time": 1_735_689_600_000_i64,
            "open": 189.8,
            "high": 191.0,
            "low": 189.0,
            "close": 190.5,
            "volume": 12_345_678,
        }],
        "cache": {
            "watermark": 1_735_689_600_000_i64,
            "complete": true,
            "market_phase": "closed",
        },
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send("GET", "/api/v1/market-data/daily/stocks/AAPL", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().map(Vec::len), Some(1), "{body}");
    assert_fixture("market_daily", &body);
}

/// 逐笔：`details` 行的 time（Unix ms）/ time_iso / volume_unit。
#[tokio::test]
async fn market_detail_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "symbol": "AAPL",
        "as_of": "2026-01-01T09:30:00-05:00",
        "count": 1,
        "volume_unit": "share",
        "details": [{
            "time": 1_735_689_600_000_i64,
            "time_iso": "2026-01-01T09:30:00-05:00",
            "price": 190.5,
            "volume": 100,
            "side": "buy",
        }],
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send(
            "GET",
            "/api/v1/market-data/details/stocks/AAPL?limit=20",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], json!(1), "{body}");
    assert_fixture("market_detail", &body);
}

/// 资金流：快照行里的可选块（只对 A 股；四类净额闭合）。
#[tokio::test]
async fn market_fund_flow_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "symbol": "600519.SH",
        "price": 1500.0,
        "currency": "CNY",
        "asset_class": "equity",
        "fund_flow": {
            "main_net": -99_238_944.0,
            "small": 31_637_952.0,
            "medium": 67_600_992.0,
            "large": -31_073_024.0,
            "super_large": -68_165_920.0,
            "main_net_percent": -1.7,
        },
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send(
            "GET",
            "/api/v1/market-data/snapshots/stocks/600519.SH",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let flow = &body["fund_flow"];
    assert_eq!(
        flow["main_net"],
        json!(-99_238_944.0),
        "main_net 是元、可为负: {body}"
    );
    assert_eq!(
        flow["main_net_percent"],
        json!(-1.7),
        "占比是百分数: {body}"
    );
    assert_fixture("market_fund_flow", &body);
}

/// 市场状态：前端读 market / afterHours / earlyHours 决定会话切分。
#[tokio::test]
async fn market_status_response_matches_fixture() {
    let upstream = spawn_market_upstream(json!({
        "market": "open",
        "afterHours": false,
        "earlyHours": false,
        "serverTime": "2026-01-01T09:30:00-05:00",
        "timezone": "America/New_York",
        "exchanges": { "NASDAQ": "open" },
    }))
    .await;
    let harness = Harness::with_market_base_url(&upstream.base_url);

    let (status, body) = harness
        .send("GET", "/api/v1/market-data/market-status", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["market"], json!("open"), "{body}");
    assert_fixture("market_status", &body);
}

// ---------------------------------------------------------------- 行情工具 artifact

/// 离线的行情网关：按顺序回放预置回包（不碰 HTTP / 缓存）。
#[derive(Debug)]
struct FixtureMarketGateway {
    replies: Mutex<VecDeque<Result<MarketReply, MarketGatewayError>>>,
}

impl FixtureMarketGateway {
    fn new(replies: Vec<Result<MarketReply, MarketGatewayError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
        })
    }
}

#[async_trait]
impl MarketGateway for FixtureMarketGateway {
    async fn fetch(&self, _request: MarketRequest) -> Result<MarketReply, MarketGatewayError> {
        self.replies
            .lock()
            .expect("行情回包锁未被毒化")
            .pop_front()
            .unwrap_or(Err(MarketGatewayError::Unavailable {
                message: "fixture 没有更多预置回包".to_owned(),
            }))
    }
}

fn market_reply(data: Value) -> MarketReply {
    MarketReply {
        data,
        as_of: "2026-11-28T02:30:00.000Z".to_owned(),
        stale: false,
        source: "upstream".to_owned(),
    }
}

/// 调一次行情工具，取 `content.artifact`。
async fn market_tool_artifact(registry: &ToolRegistry, name: &str, args: Value) -> Value {
    let tool = registry.get(name).expect("行情工具已注册");
    let ctx = ToolCtx {
        thread_id: ThreadId::now(),
        run_id: RunId::now(),
        call_id: "call-shape".to_owned(),
        turn_id: Some(TurnId::now()),
        preapproved: false,
    };
    let output = tool.call(&ctx, args).await.expect("行情工具调用成功");
    let content: Value = serde_json::from_str(&output.content).expect("工具 content 是 JSON");
    content["artifact"].clone()
}

/// 三个行情工具的 artifact 是前端卡片的契约：`quote` / `stock_prices` /
/// `market_overview`，直接拿 fixture 的 `required` 段校验（与 HTTP 响应同一套
/// `check_shape`）。
#[tokio::test]
async fn market_tool_artifacts_match_their_fixtures() {
    let gateway = FixtureMarketGateway::new(vec![
        Ok(market_reply(json!({
            "snapshots": [{
                "symbol": "AAPL",
                "name": "Apple Inc.",
                "price": 245.10,
                "change": 1.20,
                "change_percent": 0.49,
                "previous_close": 243.90,
                "open": 244.00,
                "high": 246.00,
                "low": 243.50,
                "volume": 55_000_000_i64,
                "currency": "USD",
                "asset_class": "equity",
                "tier": "realtime",
                "freshness": { "label": "live", "measured": true, "lag_s": 2, "source": "fixture" },
                "as_of": 1_764_300_000_000_i64,
            }],
            "count": 1,
        }))),
        Ok(market_reply(json!({
            "symbol": "600519.SH",
            "currency": "CNY",
            "timezone": "Asia/Shanghai",
            "price_treatment": "raw",
            "count": 2,
            "data": [
                { "time": 1_759_276_800_000_i64, "open": 1600.0, "high": 1620.0, "low": 1590.0, "close": 1610.0, "volume": 1_200_000 },
                { "time": 1_759_363_200_000_i64, "open": 1610.0, "high": 1690.0, "low": 1605.0, "close": 1680.5, "volume": 1_500_000 },
            ],
        }))),
        Ok(market_reply(json!({
            "snapshots": [{
                "symbol": "GSPC",
                "name": "S&P 500",
                "asset_class": "index",
                "price": 6845.20,
                "change": -12.40,
                "change_percent": -0.18,
                "open": 6850.0,
                "high": 6860.0,
                "low": 6830.0,
                "volume": 1000,
            }],
            "count": 1,
        }))),
        Ok(market_reply(json!({
            "market": "open",
            "afterHours": false,
            "earlyHours": false,
            "serverTime": "2026-11-28T02:30:05.000Z",
            "providers": ["polygon"],
        }))),
    ]);
    let registry = with_market_tools(ToolRegistry::new(), MarketToolsDeps::enabled(gateway));

    let quote =
        market_tool_artifact(&registry, GET_QUOTE_TOOL, json!({ "symbols": ["AAPL"] })).await;
    assert_fixture("market_quote_artifact", &quote);

    let daily = market_tool_artifact(
        &registry,
        GET_DAILY_PRICES_TOOL,
        json!({ "symbol": "600519.SH", "start_date": "2025-10-01", "end_date": "2025-10-31" }),
    )
    .await;
    assert_fixture("market_stock_prices_artifact", &daily);

    let overview = market_tool_artifact(&registry, GET_MARKET_OVERVIEW_TOOL, json!({})).await;
    assert_fixture("market_overview_artifact", &overview);
}

/// 未配置上游（且原生关闭）：503 `market_unconfigured`，不是空数组。
#[tokio::test]
async fn market_unconfigured_is_503_with_fixture() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/v1/market-data/snapshots/stocks/AAPL", None)
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["detail"]["code"],
        json!("market_unconfigured"),
        "{body}"
    );
    assert!(
        body.get("data").is_none() && body.get("snapshots").is_none(),
        "不能返回伪造数据: {body}"
    );
    assert_fixture("market_error", &body);
}

// ---------------------------------------------------------------- 图表标注

/// `GET .../chart-annotations?symbol=`：按 chart_id 分组（该标的全部 timeframe）。
#[tokio::test]
async fn chart_annotations_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let annotation_id = Uuid::now_v7();
    harness
        .seed_chart_annotation(&workspace_id, annotation_id)
        .await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/chart-annotations?symbol=GOOGL"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace_id"], json!(workspace_id), "{body}");
    assert_eq!(body["charts"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["charts"][0]["chart_id"], json!("GOOGL:1day"), "{body}");
    assert_eq!(
        body["charts"][0]["annotations"][0]["annotation_id"],
        json!(annotation_id.to_string()),
        "{body}"
    );
    assert_fixture("chart_annotations", &body);
}

// ---------------------------------------------------------------- reviews

/// `GET .../code-reviews?thread_id=`：裸数组，行是前端 ReviewView。
#[tokio::test]
async fn review_list_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let created = harness.create_thread().await;
    let thread_id = created["thread_id"]
        .as_str()
        .expect("201 响应必须带 thread_id")
        .to_owned();
    let owner = harness.user_id().await;
    let (review_id, _) = harness.seed_review(&workspace_id, &thread_id, &owner).await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/code-reviews?thread_id={thread_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body[0]["id"], json!(review_id.to_string()), "{body}");
    assert_eq!(body[0]["comment_count"], json!(1), "{body}");
    assert_eq!(body[0]["unread"], json!(1), "{body}");
    assert_fixture("review_list", &body);
}

/// `GET .../code-reviews/{id}/comments`：裸数组，行是 ReviewComment（含 messages）。
#[tokio::test]
async fn review_comment_response_matches_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let created = harness.create_thread().await;
    let thread_id = created["thread_id"]
        .as_str()
        .expect("201 响应必须带 thread_id")
        .to_owned();
    let owner = harness.user_id().await;
    let (review_id, comment_id) = harness.seed_review(&workspace_id, &thread_id, &owner).await;

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body[0]["id"], json!(comment_id.to_string()), "{body}");
    assert_eq!(
        body[0]["messages"].as_array().map(Vec::len),
        Some(1),
        "{body}"
    );
    assert_eq!(body[0]["messages"][0]["seq"], json!(1), "{body}");
    assert_eq!(body[0]["unread"], json!(true), "{body}");
    assert_fixture("review_comment", &body);
}

/// 不存在的 review：404 + `detail.message`（这个模块没有机器可读码）。
#[tokio::test]
async fn review_missing_is_404_with_fixture() {
    let harness = Harness::new();
    let workspace_id = harness.home_workspace().await;
    let missing = Uuid::now_v7();

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}/code-reviews/{missing}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["message"], json!("review 不存在"), "{body}");
    assert_fixture("review_error", &body);
}

// ---------------------------------------------------------------- MCP OAuth

/// `GET /mcp/oauth/callback` 没有 state：400 `oauth_state_invalid`（不带 Bearer
/// 也一样；这里只验错误形状）。
#[tokio::test]
async fn mcp_oauth_callback_without_state_matches_fixture() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/v1/mcp/oauth/callback", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["detail"]["code"],
        json!("oauth_state_invalid"),
        "{body}"
    );
    assert_fixture("mcp_oauth_error", &body);
}

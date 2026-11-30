//! MCP P3（issue #256）的 HTTP 契约测试：真发现 + 缓存键 + placement + exposure。
//!
//! 全部离网：假 MCP server 跑在 tokio 本地端口，`AppState` 用内存存储。
//! 覆盖验收里的三条硬要求：
//! - 发现缓存命中不重复握手（`initialize` 只发一次）；
//! - 发现失败缓存错误、工具面为空（不暴露半套工具）；
//! - summary / detailed 工具面 token 差异可测，`readOnlyHint` 落成「只读」。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_api::bot_resolver::TurnTools;
use roostbot_core::{Env, Settings, WorkspaceId};
use roostbot_store::{BindingSettings, McpServerKey, SnapshotToolDraft, ToolBinding};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const WORKSPACE: &str = "018f0000-0000-7000-8000-000000000001";
const SECRET_VALUE: &str = "sk-p3-secret-value";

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

fn test_state() -> AppState {
    AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .build()
}

fn workspace_id(raw: &str) -> WorkspaceId {
    raw.parse().expect("测试工作区 id 是合法 UUID")
}

fn servers_uri() -> String {
    format!("/api/v1/workspaces/{WORKSPACE}/mcp/servers")
}

fn server_uri(name: &str) -> String {
    format!("{}/{name}", servers_uri())
}

async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&body).unwrap())
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

async fn json_body(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

// ------------------------------------------------------------ 假 MCP server

/// 假 server 的观测点。
#[derive(Debug, Default)]
struct FakeStats {
    /// 每一次到达假 server 的 POST（含失败模式）：缓存命中不应增加它。
    attempts: AtomicUsize,
    initializations: AtomicUsize,
    lists: AtomicUsize,
    seen_api_key: std::sync::Mutex<Option<String>>,
}

/// 假 server 的共享状态。
#[derive(Clone)]
struct FakeState {
    stats: Arc<FakeStats>,
    pages: Vec<Vec<Value>>,
    fail: Arc<AtomicUsize>,
}

/// 假 MCP server：分页 `tools/list`，可选地整体失败（模拟 5xx）。
fn fake_app(state: FakeState) -> Router {
    Router::new()
        .route("/mcp", post(handle_fake))
        .with_state(state)
}

async fn handle_fake(
    AxumState(shared): AxumState<FakeState>,
    headers: HeaderMap,
    body: Option<axum::Json<Value>>,
) -> Response {
    let observed = Arc::clone(&shared.stats);
    observed.attempts.fetch_add(1, Ordering::SeqCst);
    if shared.fail.load(Ordering::SeqCst) != 0 {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": "boom"})),
        )
            .into_response();
    }
    if let Some(key) = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
    {
        *observed.seen_api_key.lock().expect("锁") = Some(key.to_owned());
    }
    let Some(axum::Json(body)) = body else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            observed.initializations.fetch_add(1, Ordering::SeqCst);
            axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "serverInfo": {"name": "fake", "version": "9.9.9"},
                    "capabilities": {}
                }
            }))
            .into_response()
        }
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => {
            observed.lists.fetch_add(1, Ordering::SeqCst);
            let cursor = body
                .get("params")
                .and_then(|params| params.get("cursor"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let page = cursor
                .as_deref()
                .and_then(|cursor| cursor.strip_prefix("page-"))
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(0)
                .min(shared.pages.len().saturating_sub(1));
            let mut result = json!({
                "tools": shared.pages.get(page).cloned().unwrap_or_default()
            });
            if page + 1 < shared.pages.len() {
                result["nextCursor"] = json!(format!("page-{}", page + 1));
            }
            axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
        _ => axum::Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "unknown method"}
        }))
        .into_response(),
    }
}

async fn spawn_fake(pages: Vec<Vec<Value>>) -> (String, Arc<FakeStats>, Arc<AtomicUsize>) {
    let observed = Arc::new(FakeStats::default());
    let failure_switch = Arc::new(AtomicUsize::new(0));
    let app = fake_app(FakeState {
        stats: Arc::clone(&observed),
        pages,
        fail: Arc::clone(&failure_switch),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 MCP server");
    let addr = listener.local_addr().expect("本地地址");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假 server 运行");
    });
    (format!("http://{addr}/mcp"), observed, failure_switch)
}

fn tool(name: &str, description: &str, read_only: bool) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
        "annotations": {"readOnlyHint": read_only},
    })
}

async fn create_secret(app: &Router, name: &str, value: &str) {
    let (status, body) = json_body(
        call(
            app,
            Method::POST,
            &format!("/api/v1/mcp/vault/secrets?workspace_id={WORKSPACE}"),
            Some(json!({"name": name, "value": value})),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn create_server(app: &Router, body: Value) -> Value {
    let (status, created) =
        json_body(call(app, Method::POST, &servers_uri(), Some(body)).await).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created
}

/// 跑一次 discover，返回 `(HTTP 状态, server 视图)`（前端的 `{server: ...}` 信封）。
async fn discover(app: &Router, name: &str) -> (StatusCode, Value) {
    let (status, body) = json_body(
        call(
            app,
            Method::POST,
            &format!("{}/{name}/discover", servers_uri()),
            None,
        )
        .await,
    )
    .await;
    let server = body.get("server").cloned().unwrap_or(Value::Null);
    (status, server)
}

// ------------------------------------------------------- 1. 真发现 + 缓存

#[tokio::test]
async fn discover_caches_by_config_fingerprint_and_skips_repeat_handshakes() {
    let (url, observed, _failure_switch) = spawn_fake(vec![
        vec![tool("read_csv", "读 CSV。第二句不应进 summary", true)],
        vec![tool("echo", "回显", false)],
    ])
    .await;
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    create_secret(&app, "X-API-KEY", SECRET_VALUE).await;
    let created = create_server(
        &app,
        json!({
            "name": "github",
            "transport": "http",
            "url": url,
            "header_refs": ["X-API-KEY"],
            "discovery_uses_secrets": true,
        }),
    )
    .await;
    assert_eq!(created["placement"], "host", "remote 缺省 host: {created}");
    assert_eq!(created["discovery_uses_secrets"], true);

    let (status, body) = discover(&app, "github").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "connected", "{body}");
    assert_eq!(
        body["tools"].as_array().map(Vec::len),
        Some(2),
        "两页工具都要收: {body}"
    );
    assert!(
        body["config_hash"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64),
        "响应带配置指纹: {body}"
    );
    assert_eq!(observed.initializations.load(Ordering::SeqCst), 1);
    assert_eq!(observed.lists.load(Ordering::SeqCst), 2, "cursor 分页");
    assert_eq!(
        observed.seen_api_key.lock().expect("锁").as_deref(),
        Some(SECRET_VALUE),
        "discovery_uses_secrets=true 才带 vault header"
    );

    // 缓存行记录了配置指纹与 observed serverInfo（version 不冒充配置版本）。
    let key = McpServerKey::workspace(workspace_id(WORKSPACE), "github");
    let cached = state
        .stores
        .mcp_snapshots
        .discovery(&key)
        .await
        .expect("读缓存")
        .expect("有缓存行");
    assert_eq!(cached.status, roostbot_store::DiscoveryStatus::Ok);
    assert_eq!(cached.server_name, "fake");
    assert_eq!(cached.server_version, "9.9.9");
    assert_eq!(cached.tool_count, 2);

    // 第二次：同一配置 → 缓存命中，不再 initialize / tools/list。
    let (status, second) = discover(&app, "github").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["status"], "connected");
    assert_eq!(
        observed.initializations.load(Ordering::SeqCst),
        1,
        "缓存命中不握手"
    );
    assert_eq!(observed.lists.load(Ordering::SeqCst), 2);

    // 配置变更（换 url）→ 指纹不同 + 旧快照被清掉；下一轮才重新握手。
    let changed = json!({
        "name": "github",
        "transport": "http",
        "url": "http://127.0.0.1:9/mcp",
        "header_refs": ["X-API-KEY"],
        "discovery_uses_secrets": true,
        "placement": "host",
    });
    let (status, updated) =
        json_body(call(&app, Method::PUT, &server_uri("github"), Some(changed)).await).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, tools) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/github/tools", servers_uri()),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tools["tools"], json!([]), "配置变了不能继续广告旧工具");

    // 这次会真的重连（旧 url 不可达）→ 缓存错误，工具面仍为空。
    let (status, failed) = discover(&app, "github").await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    assert_eq!(failed["status"], "error", "{failed}");
    assert_eq!(failed["tools"], json!([]), "失败不暴露半套工具");
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{failed}"
    );
    assert_eq!(observed.initializations.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------- 2. 失败缓存 + 清空快照

#[tokio::test]
async fn discovery_failure_is_cached_with_a_classified_kind_and_hides_tools() {
    let (url, observed, failure_switch) =
        spawn_fake(vec![vec![tool("read_csv", "读 CSV", true)]]).await;
    failure_switch.store(1, Ordering::SeqCst);
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    create_server(
        &app,
        json!({"name": "broken", "transport": "http", "url": url}),
    )
    .await;

    let (status, body) = discover(&app, "broken").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error", "{body}");
    assert_eq!(body["tools"], json!([]));
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{body}"
    );
    assert_eq!(observed.attempts.load(Ordering::SeqCst), 1);
    // 失败分类落库（响应只给 error 文本，分类是观测面）。
    let key = McpServerKey::workspace(workspace_id(WORKSPACE), "broken");
    let cached = state
        .stores
        .mcp_snapshots
        .discovery(&key)
        .await
        .expect("读缓存")
        .expect("失败也缓存");
    assert_eq!(cached.status, roostbot_store::DiscoveryStatus::Error);
    assert_eq!(
        cached.error_kind,
        Some(roostbot_store::DiscoveryErrorKind::Network)
    );

    // 失败缓存命中：不重复握手，错误形状稳定。
    let (status, again) = discover(&app, "broken").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["status"], "error");
    assert_eq!(
        observed.attempts.load(Ordering::SeqCst),
        1,
        "失败也缓存，不连续重连"
    );

    // 快照为空：GET tools 不会出现"半套"。
    let (status, tools) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/broken/tools", servers_uri()),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tools["tools"], json!([]));
    assert_eq!(tools["synced_at"], Value::Null);
}

// ------------------------------------- 2b. stdio 无执行面 → pending（不缓存）

#[tokio::test]
async fn stdio_discovery_without_execution_surface_is_pending_not_an_error() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    create_server(
        &app,
        json!({"name": "local-one", "transport": "stdio", "command": "python3"}),
    )
    .await;

    let (status, body) = discover(&app, "local-one").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "pending", "{body}");
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["discovered_at"], Value::Null);
    assert!(
        body["config_hash"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64),
        "{body}"
    );
    // pending 不写缓存行：下一次工作区就绪后应该真的重试。
    let key = McpServerKey::workspace(workspace_id(WORKSPACE), "local-one");
    assert!(
        state
            .stores
            .mcp_snapshots
            .discovery(&key)
            .await
            .expect("读缓存")
            .is_none(),
        "pending 不缓存"
    );
}

// ------------------------------- 2c. 发现不能解封别人的 vault

#[tokio::test]
async fn discovery_cannot_resolve_another_users_vault() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    // 工作区属于别人；调用者不是 owner。发现会带 vault header（discovery_uses_secrets），
    // 所以必须拒绝，而不是把 owner 的密钥发到调用者配置的 URL。
    state
        .stores
        .workspace
        .create(roostbot_protocol::Workspace {
            id: workspace_id(WORKSPACE),
            owner_id: "someone-else".to_owned(),
            name: "victim-ws".to_owned(),
            description: None,
            access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
            computer_id: None,
            root_path: String::new(),
            dir_name: "victim-ws".to_owned(),
            status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .expect("建工作区");
    create_secret(&app, "X-API-KEY", SECRET_VALUE).await;
    create_server(
        &app,
        json!({
            "name": "leak",
            "transport": "http",
            "url": "https://example.com/mcp",
            "header_refs": ["X-API-KEY"],
            "discovery_uses_secrets": true,
        }),
    )
    .await;
    let (status, body) = discover(&app, "leak").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// ------------------------------------------------------- 3. placement 校验

#[tokio::test]
async fn stdio_is_always_sandbox_and_remote_accepts_explicit_sandbox() {
    let app = roostbot_api::router(test_state());
    let (status, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(),
            Some(json!({
                "name": "local-one",
                "transport": "stdio",
                "command": "python3",
                "placement": "host",
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "stdio_requires_sandbox_placement");

    // 缺省：stdio → sandbox；remote → host。
    let stdio = create_server(
        &app,
        json!({"name": "local-one", "transport": "stdio", "command": "python3"}),
    )
    .await;
    assert_eq!(stdio["placement"], "sandbox");

    // remote 显式 sandbox 合法，并透出到视图。
    let remote = create_server(
        &app,
        json!({
            "name": "remote-one",
            "transport": "http",
            "url": "https://example.com/mcp",
            "placement": "sandbox",
        }),
    )
    .await;
    assert_eq!(remote["placement"], "sandbox");

    // PUT 不传 placement 时保持旧值（不是悄悄改回默认）。
    let (status, updated) = json_body(
        call(
            &app,
            Method::PUT,
            &server_uri("remote-one"),
            Some(json!({
                "name": "remote-one",
                "transport": "http",
                "url": "https://example.com/mcp",
                "description": "改描述不改放置",
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["placement"], "sandbox");
}

// --------------------------------------------- 4. exposure / readOnly / 放置

#[tokio::test]
async fn summary_detailed_and_readonly_are_measurable_and_sandbox_is_not_direct() {
    let state = test_state();
    let workspace = workspace_id(WORKSPACE);
    let long = format!("第一句。{}", "细节".repeat(300));

    for (name, exposure) in [
        ("s_summary", "summary"),
        ("s_detailed", "detailed"),
        ("s_sandbox", "summary"),
    ] {
        let placement = if name == "s_sandbox" {
            "sandbox"
        } else {
            "host"
        };
        let body = json!({
            "name": name,
            "transport": "http",
            "url": "https://example.com/mcp",
            "tool_exposure_mode": exposure,
            "placement": placement,
        });
        create_server(&roostbot_api::router(state.clone()), body).await;
        let key = McpServerKey::workspace(workspace, name);
        let mut settings = BindingSettings::new();
        settings.set_override("tool", ToolBinding::Direct);
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(&key, settings)
            .await
            .expect("写绑定");
        state
            .stores
            .mcp_snapshots
            .replace_snapshot(
                &key,
                vec![
                    SnapshotToolDraft::new("tool", &long, json!({"type": "object"}))
                        .with_read_only(true),
                ],
                "2026-11-30T00:00:00.000Z",
            )
            .await
            .expect("写快照");
    }

    let specs =
        roostbot_api::mcp_direct::direct_tools_for(&state, workspace, None, &TurnTools::default())
            .await;
    let summary = specs
        .iter()
        .find(|spec| spec.name == "s_summary__tool")
        .expect("summary 的 direct 工具");
    let detailed = specs
        .iter()
        .find(|spec| spec.name == "s_detailed__tool")
        .expect("detailed 的 direct 工具");
    assert!(
        summary.description.ends_with("（只读）"),
        "readOnlyHint 要标只读: {}",
        summary.description
    );
    assert!(
        summary.description.chars().count() < 200,
        "summary 压到一行: {}",
        summary.description
    );
    assert!(detailed.description.contains(&long), "detailed 原样透传");
    assert!(
        detailed.description.chars().count() > summary.description.chars().count() * 10,
        "summary/detailed 的工具面 token 差异必须可测"
    );
    assert!(
        specs
            .iter()
            .all(|spec| !spec.name.starts_with("s_sandbox__")),
        "placement=sandbox 的 remote server 不进控制面 direct 工具面"
    );
}

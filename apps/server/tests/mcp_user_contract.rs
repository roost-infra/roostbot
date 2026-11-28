//! MCP 批次 5b 的 HTTP 契约测试：用户级 server（跨工作区）、内置目录、OAuth 最小面，
//! 以及"明确不做"的 4 类确实不存在（统一 404）。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储；内置清单与 OAuth 配置都
//! 显式注入，不依赖进程环境变量，所以 `cargo test` 不碰数据库与真实文件系统。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, BuiltinMcpCatalog, McpOAuthConfig};
use roostbot_core::{Env, Settings, WorkspaceId};
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
use roostbot_store::{McpServerKey, SnapshotToolDraft};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const WORKSPACE: &str = "018f0000-0000-7000-8000-000000000001";
const WORKSPACE_B: &str = "018f0000-0000-7000-8000-000000000002";

const BUILTINS: &str = r#"{
  "servers": [
    {"name": "github", "description": "GitHub MCP", "transport": "stdio", "command": "npx"},
    {"name": "browser", "description": "Browser", "transport": "http",
     "url": "https://example.com/mcp"}
  ]
}"#;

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

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id() -> String {
    format!("user-{}", &TOKEN[..TOKEN.len().min(12)])
}

fn workspace_id(raw: &str) -> WorkspaceId {
    raw.parse().expect("测试工作区 id 是合法 UUID")
}

/// 注入内置清单与 OAuth 配置；`None` 目录 → 空清单（200 空列表那条用例）。
fn state_with(catalog: Option<&str>, oauth: Option<McpOAuthConfig>) -> AppState {
    let catalog = catalog.unwrap_or(r#"{"servers":[]}"#);
    let catalog = BuiltinMcpCatalog::from_json(catalog).expect("测试内置清单合法");
    let mut builder = AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .with_builtin_mcp_catalog(Arc::new(catalog));
    if let Some(config) = oauth {
        builder = builder.with_mcp_oauth_config(Arc::new(config));
    }
    builder.build()
}

fn plain_state() -> AppState {
    state_with(None, None)
}

fn builtin_state() -> AppState {
    state_with(Some(BUILTINS), None)
}

async fn seed_workspace(state: &AppState, raw: &str) {
    let id = workspace_id(raw);
    state
        .stores
        .workspace
        .create(Workspace {
            id,
            owner_id: user_id(),
            // 不能用 "home"：同一用户只允许一个 home（部分唯一索引），而本文件
            // 有些用例要给同一个用户建两个工作区。名字不参与任何断言。
            name: raw.to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            status: WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: id.to_string(),
            root_path: format!("./data/workspaces/{id}"),
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .expect("内存工作区建种子失败");
}

/// 直接往**用户级** vault 里写一个 secret（明文只在测试里，落库是密文占位）。
async fn seed_secret(state: &AppState, user_id: &str, name: &str) {
    state
        .stores
        .mcp
        .create_user_secret(
            user_id,
            name,
            b"ciphertext-placeholder".to_vec(),
            format!("sha256:{name}"),
            "",
        )
        .await
        .expect("写入测试 secret 失败");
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

async fn json_body(response: Response) -> (StatusCode, HeaderMap, Value) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn user_servers_uri() -> &'static str {
    "/api/v1/mcp/servers"
}

fn user_server_uri(name: &str) -> String {
    format!("/api/v1/mcp/servers/{name}")
}

fn workspace_servers_uri(workspace: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers")
}

/// 用户级 stdio server 的请求体。
fn user_body(name: &str, new_workspaces: bool) -> Value {
    json!({
        "name": name,
        "transport": "stdio",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-github"],
        "new_workspaces": new_workspaces,
    })
}

async fn create_user_server(app: &Router, name: &str, new_workspaces: bool) -> Value {
    let (status, _, body) = json_body(
        call(
            app,
            Method::POST,
            user_servers_uri(),
            Some(user_body(name, new_workspaces)),
        )
        .await,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "创建用户级 server 应成功: {body}"
    );
    body
}

// ------------------------------------------------------------ 1. 用户级 CRUD + 唯一性

#[tokio::test]
async fn user_server_crud_uniqueness_and_tools_cache() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());

    let (status, headers, created) = json_body(
        call(
            &app,
            Method::POST,
            user_servers_uri(),
            Some(user_body("github", false)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "github");
    assert_eq!(created["transport"], "stdio");
    assert_eq!(created["source"], "user");
    assert_eq!(created["new_workspaces"], false);
    assert_eq!(created["tools_count"], 0);
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "/api/v1/mcp/servers/github"
    );

    // 同一用户重名 → 409（唯一性在存储层，不在 handler 的"先查再写"）。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            user_servers_uri(),
            Some(user_body("github", false)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({ "detail": { "code": "server_exists", "name": "github" } })
    );

    // PUT 整条替换。
    let mut updated = user_body("github", true);
    updated["command"] = json!("uvx");
    let (status, _, body) =
        json_body(call(&app, Method::PUT, &user_server_uri("github"), Some(updated)).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["command"], "uvx");
    assert_eq!(body["new_workspaces"], true);

    // 工具缓存：默认空 + synced_at=null（不伪造）；写缓存后原样读出。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", user_server_uri("github")),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "server_name": "github",
            "order_modes": [],
            "tools": [],
            "discovered_at": null,
            "synced_at": null,
        })
    );

    // T1 起 tools 端点读工具快照（不是 mcp_servers.tools 缓存）。
    state
        .stores
        .mcp_snapshots
        .replace_snapshot(
            &McpServerKey::user(user_id(), "github"),
            vec![SnapshotToolDraft::new(
                "read_csv",
                "读 CSV",
                json!({ "type": "object" }),
            )],
            "2026-11-27T00:00:00.000Z",
        )
        .await
        .expect("写用户级工具快照");
    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", user_server_uri("github")),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["synced_at"], "2026-11-27T00:00:00.000Z");
    assert_eq!(body["tools"][0]["name"], "read_csv");
    assert_eq!(body["tools"][0]["binding"], "ptc");
    assert_eq!(body["tools"][0]["source"], "default");

    // 启停 / new-workspaces 开关。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/enabled", user_server_uri("github")),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/new-workspaces", user_server_uri("github")),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "github");
    assert_eq!(body["new_workspaces"], false);
    assert_eq!(body["enabled_in_new_workspaces"], false);

    // 删除 → 204；再删 → 404。
    let (status, _, _) =
        json_body(call(&app, Method::DELETE, &user_server_uri("github"), None).await).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, body) =
        json_body(call(&app, Method::DELETE, &user_server_uri("github"), None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "server_not_found");
}

// ------------------------------------------------------------ 2. 不自动带入

#[tokio::test]
async fn new_workspaces_false_is_absent_from_workspace_list() {
    let state = plain_state();
    seed_workspace(&state, WORKSPACE).await;
    let app = roostbot_api::router(state.clone());
    create_user_server(&app, "github", false).await;

    let (status, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["servers"],
        json!([]),
        "new_workspaces=false 不能出现在工作区列表"
    );
}

// ------------------------------------------------------------ 3. 自动带入 + source

#[tokio::test]
async fn new_workspaces_true_is_inherited_with_source_user() {
    let state = plain_state();
    seed_workspace(&state, WORKSPACE).await;
    let app = roostbot_api::router(state.clone());
    create_user_server(&app, "github", true).await;

    let (status, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    let rows = body["servers"].as_array().expect("servers 必须是数组");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "github");
    assert_eq!(rows[0]["source"], "user");
    assert_eq!(rows[0]["workspace_id"], WORKSPACE);
    assert_eq!(rows[0]["transport"], "stdio");
}

// ------------------------------------------------------------ 4. 两个作用域互不覆盖

#[tokio::test]
async fn workspace_and_user_scopes_are_independent_and_deduped() {
    let state = plain_state();
    seed_workspace(&state, WORKSPACE).await;
    let app = roostbot_api::router(state.clone());

    // 工作区级同名 server。
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(json!({ "name": "shared", "transport": "stdio", "command": "npx" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // 用户级同名 server：两个作用域各自唯一，互不冲突。
    create_user_server(&app, "shared", true).await;

    // 工作区列表只出现一条，且工作区自有优先。
    let (status, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    let rows = body["servers"].as_array().expect("servers 必须是数组");
    assert_eq!(rows.len(), 1, "同名只保留作用域更具体的一条: {body}");
    assert_eq!(rows[0]["source"], "workspace");

    // 用户级那一行仍然独立存在、可改。
    let mut update = user_body("shared", true);
    update["command"] = json!("uvx");
    let (status, _, body) =
        json_body(call(&app, Method::PUT, &user_server_uri("shared"), Some(update)).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["command"], "uvx");
    assert_eq!(body["source"], "user");
}

// ------------------------------------------------------------ 5. binding 拒绝未知 secret

#[tokio::test]
async fn binding_rejects_unknown_vault_secret() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());
    create_user_server(&app, "github", false).await;

    // 该用户没有任何工作区/secret：引用一定不存在。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/binding", user_server_uri("github")),
            Some(json!({ "env_refs": ["MISSING_TOKEN"] })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({ "detail": { "code": "secret_not_found", "name": "MISSING_TOKEN" } })
    );

    // 空 body 不是"清空绑定"的隐式写法。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/binding", user_server_uri("github")),
            Some(json!({})),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "binding_required");
}

// ------------------------------------------------------------ 6. binding 接受已有 secret

#[tokio::test]
async fn binding_accepts_existing_vault_secret() {
    let state = plain_state();
    seed_workspace(&state, WORKSPACE).await;
    seed_secret(&state, &user_id(), "GH_TOKEN").await;
    let app = roostbot_api::router(state.clone());
    create_user_server(&app, "github", false).await;

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/binding", user_server_uri("github")),
            Some(json!({ "env_refs": ["GH_TOKEN"] })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["env_refs"], json!(["GH_TOKEN"]));
    assert_eq!(body["header_refs"], json!([]), "没给的引用组不动");

    // 只改 header_refs：env_refs 保留。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/binding", user_server_uri("github")),
            Some(json!({ "header_refs": ["GH_TOKEN"] })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["env_refs"], json!(["GH_TOKEN"]));
    assert_eq!(body["header_refs"], json!(["GH_TOKEN"]));
}

// ------------------------------------------------------------ 7. import 整体原子

#[tokio::test]
async fn import_is_atomic_and_rejects_batch_duplicates() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());
    let import_uri = format!("{}/import", user_servers_uri());

    // 第 3 条（0-based index 2）名字非法：前两条一条都不能落库。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &import_uri,
            Some(json!([
                user_body("alpha", true),
                user_body("beta", true),
                user_body("Bad Name", true),
                user_body("gamma", true),
            ])),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "import_invalid");
    assert_eq!(body["detail"]["index"], 2);
    assert!(
        state
            .stores
            .mcp_user
            .list_servers(&user_id())
            .await
            .unwrap()
            .is_empty(),
        "任一条非法，整批都不能落库"
    );

    // 批次内重名也是同一个原子性规则。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &import_uri,
            Some(json!([user_body("alpha", true), user_body("alpha", true)])),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["index"], 1);
    assert!(body["detail"]["reason"].as_str().unwrap().contains("重复"));

    // 合法批次：支持 {"servers": [...]} 包装，整体写入。
    let (status, _, created) = json_body(
        call(
            &app,
            Method::POST,
            &import_uri,
            Some(json!({ "servers": [user_body("alpha", true), user_body("beta", true)] })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["results"].as_array().unwrap().len(), 2);
    assert_eq!(created["created"], 2);
    assert_eq!(
        state
            .stores
            .mcp_user
            .list_servers(&user_id())
            .await
            .unwrap()
            .len(),
        2
    );
}

// ------------------------------------------------------------ 8. import 引用不存在

#[tokio::test]
async fn import_rejects_missing_secret_without_writing_anything() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());
    let import_uri = format!("{}/import", user_servers_uri());

    let mut with_ref = user_body("alpha", false);
    with_ref["env_refs"] = json!(["MISSING_TOKEN"]);
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &import_uri,
            Some(json!([user_body("beta", false), with_ref])),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "import_invalid");
    assert_eq!(body["detail"]["index"], 1);
    assert!(
        body["detail"]["reason"]
            .as_str()
            .unwrap()
            .contains("MISSING_TOKEN")
    );
    assert!(
        state
            .stores
            .mcp_user
            .list_servers(&user_id())
            .await
            .unwrap()
            .is_empty()
    );
}

// ------------------------------------------------------------ 9. 上限 20

#[tokio::test]
async fn user_server_limit_is_twenty() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());
    for index in 0..20 {
        create_user_server(&app, &format!("server{index}"), false).await;
    }
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            user_servers_uri(),
            Some(user_body("overflow", false)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({ "detail": { "code": "too_many_servers", "limit": 20 } })
    );
}

// ------------------------------------------------------------ 10. 内置清单为空

#[tokio::test]
async fn builtin_catalog_missing_returns_empty_200() {
    let state = plain_state();
    let app = roostbot_api::router(state);
    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/builtin-servers", None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "servers": [] }));
}

// ------------------------------------------------------------ 10b. 预设目录（issue #34）

/// 迁移自 dsalpha 的 5 个带 `mcp.json` 的包：默认 disabled，但必须列出来，
/// 且带 `disabled_reason` / `requires` / server 清单；env 只回 key 名。
#[tokio::test]
async fn preset_catalog_lists_migrated_packs_as_disabled() {
    let state = plain_state();
    let app = roostbot_api::router(state);
    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/presets", None).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let presets = body["presets"].as_array().expect("presets 是数组");

    for expected in [
        "a-share",
        "alternative-data",
        "langalpha-market-data",
        "sec-filings",
        "yfinance",
    ] {
        let preset = presets
            .iter()
            .find(|preset| preset["name"] == expected)
            .unwrap_or_else(|| panic!("预设列表缺 {expected}: {body}"));
        assert_eq!(preset["enabled"], false, "{expected} 默认必须 disabled");
        assert!(
            preset["disabled_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{expected} 缺 disabled_reason: {preset}"
        );
        assert!(
            !preset["requires"]
                .as_array()
                .expect("requires 数组")
                .is_empty(),
            "{expected} 缺 requires: {preset}"
        );
        let servers = preset["servers"].as_array().expect("servers 数组");
        assert!(!servers.is_empty(), "{expected} 缺 servers: {preset}");
        for server in servers {
            assert_eq!(server["transport"], "stdio", "{expected}: {server}");
            assert!(
                server["command"].as_str().is_some_and(|c| !c.is_empty()),
                "{expected} 的 server 缺 command: {server}"
            );
            // env 只回 key 名，永不回 value（value 将来可能带 key）。
            for key in server["env_keys"].as_array().expect("env_keys 数组") {
                assert!(
                    key.as_str().is_some_and(|key| !key.contains('=')),
                    "env_keys 只能是名字: {server}"
                );
            }
        }
    }
}

// ------------------------------------------------------------ 11. 内置清单 + 用户状态

#[tokio::test]
async fn builtin_list_merges_catalog_with_user_toggle() {
    let state = builtin_state();
    let app = roostbot_api::router(state);
    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/builtin-servers", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let servers = body["servers"].as_array().expect("servers 是数组");
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0]["name"], "github");
    assert_eq!(servers[0]["transport"], "stdio");
    assert_eq!(servers[0]["enabled"], true, "没有显式行 = 启用");
    assert_eq!(servers[1]["transport"], "http");

    assert_eq!(
        call(
            &app,
            Method::PATCH,
            "/api/v1/mcp/builtin-servers/browser/enabled",
            Some(json!({ "enabled": false })),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let (_, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/builtin-servers", None).await).await;
    assert_eq!(body["servers"][0]["enabled"], true);
    assert_eq!(body["servers"][1]["enabled"], false);
}

// ------------------------------------------------------------ 12. 内置开关幂等

#[tokio::test]
async fn builtin_enable_is_idempotent() {
    let state = builtin_state();
    let app = roostbot_api::router(state.clone());
    let uri = "/api/v1/mcp/builtin-servers/github/enabled";

    for _ in 0..2 {
        let (status, _, body) =
            json_body(call(&app, Method::PATCH, uri, Some(json!({ "enabled": false }))).await)
                .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "name": "github", "enabled": false }));
    }
    assert_eq!(
        state
            .stores
            .mcp_user
            .builtin_enabled(&user_id())
            .await
            .unwrap()
            .get("github"),
        Some(&false)
    );

    let (_, _, body) =
        json_body(call(&app, Method::PATCH, uri, Some(json!({ "enabled": true }))).await).await;
    assert_eq!(body["enabled"], true);

    // 清单里没有的名字 → 404 `builtin_not_found`。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            "/api/v1/mcp/builtin-servers/nope/enabled",
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "builtin_not_found");
}

// ------------------------------------------------------------ 13. 内置 tools 503

#[tokio::test]
async fn builtin_tools_without_execution_surface_is_503() {
    let state = builtin_state();
    let app = roostbot_api::router(state);
    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            "/api/v1/mcp/builtin-servers/github/tools",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"]["code"], "sandbox_not_ready");
    assert_eq!(body["detail"]["builtin"], "github");
    assert!(
        body["detail"]["tools"].is_null(),
        "503 里不能夹带伪造的工具清单: {body}"
    );

    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            "/api/v1/mcp/builtin-servers/nope/tools",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "builtin_not_found");
}

// ------------------------------------------------------------ 14. oauth 未配置 503

#[tokio::test]
async fn oauth_start_without_deployment_config_is_503() {
    let state = plain_state();
    let app = roostbot_api::router(state.clone());
    // 即便 server 不存在也先报"这个部署没有 OAuth"：这是部署事实，不是资源事实。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            "/api/v1/mcp/servers/github/oauth/start",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({
            "detail": {
                "code": "mcp_oauth_unconfigured",
                "hint": "部署未配置 ROOSTBOT_MCP_OAUTH_AUTHORIZE_URL / CLIENT_ID / REDIRECT_URI",
            }
        })
    );
}

// ------------------------------------------------------------ 15. oauth 已配置 200

#[tokio::test]
async fn oauth_start_with_config_returns_authorize_url() {
    let config = McpOAuthConfig::new(
        "https://auth.example.com/authorize",
        "roostbot-client",
        "https://app.example.com/api/v1/mcp/oauth/callback",
        None,
    );
    let state = state_with(None, Some(config));
    let app = roostbot_api::router(state.clone());
    create_user_server(&app, "github", false).await;

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            "/api/v1/mcp/servers/github/oauth/start",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let url = body["authorize_url"]
        .as_str()
        .expect("authorize_url 是字符串");
    assert!(url.starts_with("https://auth.example.com/authorize?response_type=code"));
    assert!(url.contains("client_id=roostbot-client"));
    assert!(url.contains(
        "redirect_uri=https%3A%2F%2Fapp.example.com%2Fapi%2Fv1%2Fmcp%2Foauth%2Fcallback"
    ));
    assert!(
        url.contains(&format!("state={}", body["state"].as_str().unwrap())),
        "state 必须出现在授权 URL 里"
    );
    assert_eq!(body["expires_in"], 600);

    // 配置好了才轮到资源存在性：不存在的 server → 404。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            "/api/v1/mcp/servers/nope/oauth/start",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "server_not_found");
}

// ------------------------------------------------------------ 16. 明确不做 / 诚实空

#[tokio::test]
async fn excluded_routes_are_absent() {
    let app = roostbot_api::router(plain_state());

    // 券商连接：v1 **明确非目标** → 501 `brokerages_unsupported`（空列表会读成
    // "你还没连券商"，是撒谎）；"开关 / 图标"没有对象，仍然 404（不假造成功）。
    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/brokerages", None).await).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["detail"]["code"], "brokerages_unsupported");
    let (status, _, _) = json_body(
        call(
            &app,
            Method::PATCH,
            "/api/v1/mcp/brokerages/ibkr/enabled",
            Some(json!({ "enabled": true })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/brokerages/ibkr/icon", None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 密钥永不回显：reveal 永不做。
    let (status, _, _) = json_body(
        call(
            &app,
            Method::GET,
            "/api/v1/mcp/vault/secrets/GH_TOKEN/reveal",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // OAuth 5 条已经在 `feat/mcp-oauth` 落地（routes/mcp_oauth.rs），
    // 它们的契约测试在 `mcp_oauth::tests` 里；这里不再断言"不存在"。
}

// ------------------------------------------------------------ 17. 工作区级行为不变

#[tokio::test]
async fn workspace_level_behavior_is_unchanged() {
    let state = plain_state();
    seed_workspace(&state, WORKSPACE).await;
    let app = roostbot_api::router(state.clone());

    // 工作区级创建 / 列表 / 改 / 启停 / 工具缓存全部照旧。
    let (status, _, _created) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(json!({
                "name": "github",
                "transport": "stdio",
                "command": "npx",
                "args": ["-y", "pkg"],
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // 新增字段是增量：工作区级行标 source=workspace，不会多出用户级字段。
    let (_, _, list) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    let list = &list["servers"];
    assert_eq!(list[0]["source"], "workspace");
    assert_eq!(list[0]["name"], "github");
    assert!(list[0].get("new_workspaces").is_none());

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("/api/v1/workspaces/{WORKSPACE}/mcp/servers/github/enabled"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);

    // 用户级路由看不到工作区级的行；两边互不串。
    let (status, _, _) = json_body(
        call(
            &app,
            Method::PUT,
            &user_server_uri("github"),
            Some(user_body("github", false)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", user_server_uri("github")),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        state
            .stores
            .mcp_user
            .list_servers(&user_id())
            .await
            .unwrap()
            .is_empty()
    );

    // 工作区级跨工作区汇总仍只含工作区级行。
    let (status, _, summary) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/servers", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let rows = summary["servers"].as_array().expect("servers 必须是数组");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["workspace_id"], WORKSPACE);
    assert_eq!(rows[0]["name"], "github");

    // 第二个工作区：不同工作区的同名 server 依然各自独立。
    seed_workspace(&state, WORKSPACE_B).await;
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE_B),
            Some(json!({ "name": "github", "transport": "stdio", "command": "npx" })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

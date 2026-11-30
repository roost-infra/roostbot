//! MCP P1（issue #254）的 HTTP 契约测试：builtin/user 行、workspace 级启停与
//! tombstone、`config_version` 推进、vault 引用缺失的明确报错。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储；内置清单显式注入，
//! 不依赖进程环境变量，所以 `cargo test` 不碰数据库与真实文件系统。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::bot_resolver::TurnTools;
use roostbot_api::{AppState, BuiltinMcpCatalog};
use roostbot_core::{Env, Settings, WorkspaceId};
use roostbot_store::{BindingSettings, McpServerKey, SnapshotToolDraft, ToolBinding};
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

fn state_with_builtins() -> AppState {
    let catalog = BuiltinMcpCatalog::from_json(BUILTINS).expect("测试内置清单合法");
    AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .with_builtin_mcp_catalog(Arc::new(catalog))
        .build()
}

fn workspace_servers_uri(workspace: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers")
}

fn workspace_server_uri(workspace: &str, name: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers/{name}")
}

fn workspace_enabled_uri(workspace: &str, name: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers/{name}/enabled")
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

/// 直接往用户级 vault 写一个 secret（值只是测试占位，落库不是真加密）。
async fn seed_secret(state: &AppState, name: &str) {
    state
        .stores
        .mcp
        .create_user_secret(
            &user_id(),
            name,
            b"ciphertext-placeholder".to_vec(),
            format!("sha256:{name}"),
            "",
        )
        .await
        .expect("写入测试 secret 失败");
}

fn stdio_body(name: &str) -> Value {
    json!({
        "name": name,
        "transport": "stdio",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-github"],
    })
}

// ------------------------------------------------- 1. builtin 行 + workspace tombstone

#[tokio::test]
async fn workspace_list_includes_builtins_and_version() {
    let app = roostbot_api::router(state_with_builtins());

    let (status, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["config_version"], 0, "还没改过配置: {body}");
    let rows = body["servers"].as_array().expect("servers 是数组");
    let browser = rows
        .iter()
        .find(|row| row["name"] == "browser")
        .expect("内置 browser 必须出现在工作区列表里");
    assert_eq!(browser["source"], "builtin");
    assert_eq!(browser["enabled"], true);
    assert_eq!(browser["transport"], "http");
    assert_eq!(browser["description"], "Browser");
    assert!(browser["disabled_scope"].is_null(), "{browser}");

    // 禁用内置：落 tombstone，返回有效状态。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "browser"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "browser");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["source"], "builtin");
    assert_eq!(body["disabled_scope"], "workspace");

    let (status, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["config_version"], 1,
        "tombstone 写入必须 bump 版本: {body}"
    );
    let browser = body["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "browser")
        .expect("被禁用的内置仍要出现在列表里");
    assert_eq!(browser["enabled"], false);
    assert_eq!(browser["disabled_scope"], "workspace");

    // 重新启用 = 删 tombstone。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "browser"),
            Some(json!({ "enabled": true })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert!(body["disabled_scope"].is_null(), "{body}");

    let (_, _, body) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(
        body["config_version"], 2,
        "启用（删 tombstone）也是配置变更: {body}"
    );
}

#[tokio::test]
async fn builtin_tombstone_blocks_same_name_user_row() {
    let app = roostbot_api::router(state_with_builtins());
    let (status, _, _) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "browser"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // tombstone 与用户行共用 `(workspace_id, name)` 唯一性：同名冲突由存储拒绝。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(stdio_body("browser")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "server_exists");

    // 跨 workspace 隔离：WORKSPACE_B 里同名可以建（tombstone 不跨工作区）。
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE_B),
            Some(stdio_body("browser")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

// ----------------------------------------------------- 2. 行元数据 / 版本 / vault

#[tokio::test]
async fn server_metadata_and_version_round_trip() {
    let state = state_with_builtins();
    seed_secret(&state, "TOKEN").await;
    let app = roostbot_api::router(state);

    let mut body = stdio_body("github-user");
    body["description"] = json!("GitHub 工具");
    body["instruction"] = json!("查询仓库时用它");
    body["tool_exposure_mode"] = json!("detailed");
    body["env_refs"] = json!(["TOKEN"]);
    let (status, _, created) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(body),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["description"], "GitHub 工具");
    assert_eq!(created["instruction"], "查询仓库时用它");
    assert_eq!(created["tool_exposure_mode"], "detailed");
    assert_eq!(created["config_version"], 1, "行级版本从 1 开始: {created}");

    let (_, _, list) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["config_version"], 1);
    let row = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "github-user")
        .expect("刚建的行在列表里");
    assert_eq!(row["description"], "GitHub 工具");
    assert_eq!(row["tool_exposure_mode"], "detailed");
    assert_eq!(row["missing_secrets"], json!([]));

    // 禁用再启用（引用齐全）。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "github-user"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["config_version"], 2);
    let (_, _, list) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["config_version"], 2);
}

#[tokio::test]
async fn enabling_with_missing_vault_ref_is_rejected() {
    let state = state_with_builtins();
    seed_secret(&state, "TOKEN").await;
    let app = roostbot_api::router(state.clone());

    let mut body = stdio_body("needs-token");
    body["env_refs"] = json!(["TOKEN"]);
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(body),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "needs-token"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 引用被删掉后：明确报错，且**不写入 enabled**（不启动）。
    state
        .stores
        .mcp
        .delete_user_secret(&user_id(), "TOKEN")
        .await
        .expect("删掉 secret");

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "needs-token"),
            Some(json!({ "enabled": true })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "secret_not_found");
    assert_eq!(body["detail"]["name"], "TOKEN");

    let (_, _, list) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    let row = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "needs-token")
        .expect("行还在");
    assert_eq!(row["enabled"], false, "拒绝之后必须保持禁用: {row}");
    assert_eq!(
        row["missing_secrets"],
        json!(["TOKEN"]),
        "缺失的引用要明确列出: {row}"
    );
}

#[tokio::test]
async fn user_level_enable_requires_vault_refs() {
    let state = state_with_builtins();
    seed_secret(&state, "TOKEN").await;
    let app = roostbot_api::router(state.clone());

    let mut body = stdio_body("shared");
    body["new_workspaces"] = json!(true);
    body["env_refs"] = json!(["TOKEN"]);
    let (status, _, created) =
        json_body(call(&app, Method::POST, "/api/v1/mcp/servers", Some(body)).await).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let (status, _, _) = json_body(
        call(
            &app,
            Method::PATCH,
            "/api/v1/mcp/servers/shared/enabled",
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    state
        .stores
        .mcp
        .delete_user_secret(&user_id(), "TOKEN")
        .await
        .expect("删掉 secret");
    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            "/api/v1/mcp/servers/shared/enabled",
            Some(json!({ "enabled": true })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"]["code"], "secret_not_found");
}

// --------------------------------------------------- 3. 同名冲突 / 跨 workspace 隔离

#[tokio::test]
async fn same_name_conflicts_inside_a_workspace_only() {
    let app = roostbot_api::router(state_with_builtins());
    for (workspace, name) in [(WORKSPACE, "dup"), (WORKSPACE_B, "dup")] {
        let (status, _, body) = json_body(
            call(
                &app,
                Method::POST,
                &workspace_servers_uri(workspace),
                Some(stdio_body(name)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(stdio_body("dup")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["code"], "server_exists");

    // 每个工作区只看到自己的行（builtin 行两边都有，按名字过滤掉）。
    for workspace in [WORKSPACE, WORKSPACE_B] {
        let (_, _, list) =
            json_body(call(&app, Method::GET, &workspace_servers_uri(workspace), None).await).await;
        let owned: Vec<&Value> = list["servers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["source"] == "workspace")
            .collect();
        assert_eq!(owned.len(), 1, "{workspace}: {list}");
        assert_eq!(owned[0]["name"], "dup");
    }
}

#[tokio::test]
async fn disabling_a_workspace_server_keeps_workspace_version_independent() {
    let app = roostbot_api::router(state_with_builtins());
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(stdio_body("one")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "one"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, _, list) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["config_version"], 2);
    let (_, _, other) =
        json_body(call(&app, Method::GET, &workspace_servers_uri(WORKSPACE_B), None).await).await;
    assert_eq!(
        other["config_version"], 0,
        "别的 workspace 不该被 bump: {other}"
    );
    let one = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "one")
        .expect("行还在");
    assert_eq!(one["enabled"], false);
    // 单行更新接口也仍然可读（PUT 是整条替换）。
    let (status, _, detail) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", workspace_server_uri(WORKSPACE, "one")),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["synced_at"], Value::Null);
}

// ------------------------------------- 4. 下一回合工具面：禁用后工具消失

#[tokio::test]
async fn disabling_a_server_changes_the_next_turn_tool_surface() {
    let state = state_with_builtins();
    let app = roostbot_api::router(state.clone());
    let workspace = workspace_id(WORKSPACE);

    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &workspace_servers_uri(WORKSPACE),
            Some(json!({
                "name": "gh",
                "transport": "http",
                "url": "http://127.0.0.1:9/mcp",
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 一个 direct 工具的快照（工具面的唯一来源）。
    let key = McpServerKey::workspace(workspace, "gh");
    let mut settings = BindingSettings::new();
    settings.set_override("create_issue", ToolBinding::Direct);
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
            vec![SnapshotToolDraft::new(
                "create_issue",
                "建 issue",
                json!({"type": "object"}),
            )],
            "2026-11-30T00:00:00.000Z",
        )
        .await
        .expect("写快照");

    assert_eq!(
        advertised_tools(&state, workspace).await,
        vec!["gh__create_issue".to_owned()],
        "启用时 direct 工具在下一回合工具面里"
    );

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &workspace_enabled_uri(WORKSPACE, "gh"),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    assert!(
        advertised_tools(&state, workspace).await.is_empty(),
        "禁用后下一回合工具面必须不再出现这个 server 的工具"
    );
}

/// 下一回合会广告给模型的 MCP direct 工具名。
async fn advertised_tools(state: &AppState, workspace: WorkspaceId) -> Vec<String> {
    roostbot_api::mcp_direct::direct_tools_for(state, workspace, None, &TurnTools::default())
        .await
        .into_iter()
        .map(|spec| spec.name)
        .collect()
}

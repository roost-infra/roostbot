//! MCP 批次 5a 的 HTTP 契约测试：不需要数据库，纯内存跑路由。
//!
//! 覆盖 14 条里的关键形状：CRUD、启停、import 原子性、上限、缓存读、vault 密钥
//! 不回显明文，以及 discover 在没有执行面时的 `pending`、probe 的 503。

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, WorkspaceId};
use roostbot_store::{McpServerKey, SnapshotToolDraft};
use serde_json::{Value, json};
use tower::ServiceExt;

const WORKSPACE: &str = "018f0000-0000-7000-8000-000000000001";
const WORKSPACE_B: &str = "018f0000-0000-7000-8000-000000000002";
const SECRET_VALUE: &str = "ghp_super_secret_value_123";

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
    AppState::new(test_settings(), None)
}

fn workspace_id(raw: &str) -> WorkspaceId {
    raw.parse().expect("测试工作区 id 是合法 UUID")
}

/// 发一个 JSON 请求（带 Bearer）。
async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer test-token");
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

async fn text_body(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn servers_uri(workspace: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers")
}

fn server_uri(workspace: &str, name: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/mcp/servers/{name}")
}

fn stdio_body(name: &str) -> Value {
    json!({
        "name": name,
        "transport": "stdio",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-github"],
    })
}

// ------------------------------------------------------------ 1. 建 + 列

#[tokio::test]
async fn create_and_list_server() {
    let app = roostbot_api::router(test_state());

    // stdio 没有 command → 400，且 detail 是对象。
    let mut missing = stdio_body("github");
    missing["command"] = Value::Null;
    let (status, _, body) =
        json_body(call(&app, Method::POST, &servers_uri(WORKSPACE), Some(missing)).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "command_required");

    let (status, headers, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("github")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["name"], "github");
    assert_eq!(body["transport"], "stdio");
    assert_eq!(body["command"], "npx");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["tools_count"], 0);
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        format!("/api/v1/workspaces/{WORKSPACE}/mcp/servers/github")
    );

    let (status, _, body) =
        json_body(call(&app, Method::GET, &servers_uri(WORKSPACE), None).await).await;
    assert_eq!(status, StatusCode::OK);
    let servers = body["servers"].as_array().expect("servers 必须是数组");
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["name"], "github");
    assert_eq!(servers[0]["args"][0], "-y");
}

// ------------------------------------------------------------ 2. sse/http 必填 url

#[tokio::test]
async fn sse_requires_url() {
    let app = roostbot_api::router(test_state());

    for transport in ["sse", "http"] {
        let (status, _, body) = json_body(
            call(
                &app,
                Method::POST,
                &servers_uri(WORKSPACE),
                Some(json!({ "name": "remote", "transport": transport })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{transport} 缺 url 应 400");
        assert_eq!(body["detail"]["code"], "url_required");
        assert_eq!(body["detail"]["transport"], transport);
    }

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(json!({
                "name": "remote",
                "transport": "sse",
                "url": "https://example.com/sse",
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["url"], "https://example.com/sse");
}

// ------------------------------------------------------------ 3. name 校验

#[tokio::test]
async fn invalid_name_is_400() {
    let app = roostbot_api::router(test_state());

    let too_long = "a".repeat(65);
    for bad in ["BadName", "-leading", "has space", too_long.as_str()] {
        let (status, _, body) = json_body(
            call(
                &app,
                Method::POST,
                &servers_uri(WORKSPACE),
                Some(stdio_body(bad)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?} 应被拒绝");
        assert_eq!(body["detail"]["code"], "invalid_name");
    }

    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("git-hub_2")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "合法 name 应通过");
}

// ---------------------------------------------- 4. discover：无执行面 → pending

#[tokio::test]
async fn discover_returns_pending_when_the_sandbox_is_not_ready() {
    let app = roostbot_api::router(test_state());
    assert_eq!(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("github"))
        )
        .await
        .status(),
        StatusCode::CREATED
    );

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &format!("{}/discover", server_uri(WORKSPACE, "github")),
            None,
        )
        .await,
    )
    .await;
    // 前端 `McpDiscoveryResult` 的 `pending` 分支：工作区没起时如实说"还没发现"，
    // 不是错误、也不伪造空成功（issue #256）。
    assert_eq!(status, StatusCode::OK, "{body}");
    let server = &body["server"];
    assert_eq!(server["server_name"], "github");
    assert_eq!(server["status"], "pending");
    assert_eq!(server["tools"], json!([]));
    assert_eq!(server["error"], "");
    assert_eq!(server["discovered_at"], Value::Null);
    assert!(
        server["config_hash"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64),
        "pending 也带当前配置指纹: {body}"
    );

    // 读缓存不是 discover：返回空数组 + synced_at=null，不伪造工具。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", server_uri(WORKSPACE, "github")),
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
}

// ------------------------------------------------------------ 5. 读工具快照 + 绑定

#[tokio::test]
async fn tools_returns_snapshot_with_binding_and_source() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    assert_eq!(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("github"))
        )
        .await
        .status(),
        StatusCode::CREATED
    );

    // T1 起 tools 端点读的是 mcp_tool_snapshots（不再是 mcp_servers.tools 缓存）；
    // 一次发现落库 = 整批替换快照，binding 由唯一解析函数物化。
    state
        .stores
        .mcp_snapshots
        .replace_snapshot(
            &McpServerKey::workspace(workspace_id(WORKSPACE), "github"),
            vec![SnapshotToolDraft::new(
                "read_csv",
                "读 CSV 并返回前 N 行",
                json!({ "type": "object", "properties": {} }),
            )],
            "2026-11-26T23:40:00.000Z",
        )
        .await
        .expect("写快照");

    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            &format!("{}/tools", server_uri(WORKSPACE, "github")),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["synced_at"], "2026-11-26T23:40:00.000Z");
    assert_eq!(body["tools"][0]["name"], "read_csv");
    assert_eq!(body["tools"][0]["folded_name"], "read_csv");
    assert_eq!(body["tools"][0]["description"], "读 CSV 并返回前 N 行");
    assert_eq!(body["tools"][0]["schema"]["type"], "object");
    // 没有任何 override / 预设：默认 ptc，来源 default。
    assert_eq!(body["tools"][0]["binding"], "ptc");
    assert_eq!(body["tools"][0]["source"], "default");
}

// ------------------------------------------------------------ 6. 明文永不出现

#[tokio::test]
async fn vault_secret_never_returned_in_plaintext() {
    let state = test_state();
    let app = roostbot_api::router(state.clone());
    let secrets_uri = format!("/api/v1/mcp/vault/secrets?workspace_id={WORKSPACE}");

    let (status, headers, created) = json_body(
        call(
            &app,
            Method::POST,
            &secrets_uri,
            Some(json!({ "name": "GITHUB_TOKEN", "value": SECRET_VALUE })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "GITHUB_TOKEN");
    // 形状对齐前端 `UserVaultSecret`：`masked_value` 是指纹（不是明文）。
    assert!(
        created["masked_value"]
            .as_str()
            .is_some_and(|fingerprint| fingerprint.starts_with("sha256:")),
        "响应必须带指纹: {created}"
    );
    assert_eq!(created["user_vault_secret_id"], "GITHUB_TOKEN");
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        format!("/api/v1/mcp/vault/secrets/GITHUB_TOKEN?workspace_id={WORKSPACE}")
    );
    assert!(
        created.get("value").is_none() && created.get("ciphertext").is_none(),
        "响应不能有 value/ciphertext 字段: {created}"
    );
    // GET 列表：名字 + 指纹，没有明文，也没有密文。
    let (status, list) = text_body(call(&app, Method::GET, &secrets_uri, None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!list.contains(SECRET_VALUE), "列表响应不能含明文: {list}");
    assert!(
        !list.contains("ciphertext"),
        "列表响应不能含密文字段: {list}"
    );
    assert!(list.contains("GITHUB_TOKEN"));
    assert!(list.contains("sha256:"));

    // Debug 也不许带明文：存储（含内部行）与响应视图都检查一遍。
    let store_debug = format!("{:?}", state.stores.mcp);
    assert!(
        !store_debug.contains(SECRET_VALUE),
        "存储 Debug 不能含明文: {store_debug}"
    );
    let view_debug = format!("{created:?}");
    assert!(!view_debug.contains(SECRET_VALUE), "视图 Debug 不能含明文");

    // 更新：同样不回显新值。
    let updated_value = "ghp_rotated_secret_value_456";
    let (status, updated) = text_body(
        call(
            &app,
            Method::PUT,
            &format!("/api/v1/mcp/vault/secrets/GITHUB_TOKEN?workspace_id={WORKSPACE}"),
            Some(json!({ "value": updated_value })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!updated.contains(updated_value));
    assert!(!updated.contains(SECRET_VALUE));

    // 引用存在：server 的 env_refs 可以写这个名字。
    let (status, _, _) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(json!({
                "name": "github",
                "transport": "stdio",
                "command": "npx",
                "env_refs": ["GITHUB_TOKEN"],
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 删除后列表为空。
    let (status, _) = text_body(
        call(
            &app,
            Method::DELETE,
            &format!("/api/v1/mcp/vault/secrets/GITHUB_TOKEN?workspace_id={WORKSPACE}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, list) = json_body(call(&app, Method::GET, &secrets_uri, None).await).await;
    assert_eq!(list, json!({ "secrets": [], "remaining_slots": 50 }));
}

// ------------------------------------------------------------ 7. 引用必须存在

#[tokio::test]
async fn env_ref_must_point_to_existing_secret() {
    let app = roostbot_api::router(test_state());

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(json!({
                "name": "github",
                "transport": "stdio",
                "command": "npx",
                "env_refs": ["GITHUB_TOKEN"],
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({ "detail": { "code": "secret_missing", "name": "GITHUB_TOKEN" } })
    );

    // 建好 secret 后重试同一个请求。
    assert_eq!(
        call(
            &app,
            Method::POST,
            &format!("/api/v1/mcp/vault/secrets?workspace_id={WORKSPACE}"),
            Some(json!({ "name": "GITHUB_TOKEN", "value": SECRET_VALUE })),
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(json!({
                "name": "github",
                "transport": "stdio",
                "command": "npx",
                "env_refs": ["GITHUB_TOKEN"],
                "header_refs": [],
            })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["env_refs"], json!(["GITHUB_TOKEN"]));
}

// ------------------------------------------------------------ 8. import 原子

#[tokio::test]
async fn import_is_atomic() {
    let app = roostbot_api::router(test_state());
    let uri = format!("{}/import", servers_uri(WORKSPACE));

    // 第 3 条（0-based index 2）非法：其余合法也不能落库。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &uri,
            Some(json!([
                stdio_body("alpha"),
                stdio_body("beta"),
                stdio_body("Bad Name"),
                stdio_body("gamma"),
            ])),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "import_invalid");
    assert_eq!(body["detail"]["index"], 2);

    let (_, _, list) =
        json_body(call(&app, Method::GET, &servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["servers"], json!([]), "任一条非法，整批都不能落库");

    // 合法批次：整体写入，且支持 {"servers": [...]} 包装。
    let (status, _, created) = json_body(
        call(
            &app,
            Method::POST,
            &uri,
            Some(json!({ "servers": [stdio_body("alpha"), stdio_body("beta")] })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["results"].as_array().unwrap().len(), 2);
    assert_eq!(created["created"], 2);
    let (_, _, list) =
        json_body(call(&app, Method::GET, &servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["servers"].as_array().unwrap().len(), 2);
}

// ------------------------------------------------------------ 9. 上限 20

#[tokio::test]
async fn too_many_servers_is_409() {
    let app = roostbot_api::router(test_state());
    for index in 0..20 {
        let (status, _, _) = json_body(
            call(
                &app,
                Method::POST,
                &servers_uri(WORKSPACE),
                Some(stdio_body(&format!("server{index}"))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "第 {index} 个应成功");
    }

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("server20")),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        json!({ "detail": { "code": "too_many_servers", "limit": 20 } })
    );

    // import 也受同一上限约束。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &format!("{}/import", servers_uri(WORKSPACE)),
            Some(json!([stdio_body("overflow")])),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["detail"]["code"], "too_many_servers");
}

// ------------------------------------------------------------ 10. 启停 + 删除

#[tokio::test]
async fn enable_and_delete_server() {
    let app = roostbot_api::router(test_state());
    assert_eq!(
        call(
            &app,
            Method::POST,
            &servers_uri(WORKSPACE),
            Some(stdio_body("github"))
        )
        .await
        .status(),
        StatusCode::CREATED
    );

    let (status, _, body) = json_body(
        call(
            &app,
            Method::PATCH,
            &format!("{}/enabled", server_uri(WORKSPACE, "github")),
            Some(json!({ "enabled": false })),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], false);

    let (status, _) =
        text_body(call(&app, Method::DELETE, &server_uri(WORKSPACE, "github"), None).await).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (_, _, list) =
        json_body(call(&app, Method::GET, &servers_uri(WORKSPACE), None).await).await;
    assert_eq!(list["servers"], json!([]));
}

// ------------------------------------------------------------ 11. 跨工作区汇总

#[tokio::test]
async fn cross_workspace_summary() {
    let app = roostbot_api::router(test_state());
    for (workspace, name) in [(WORKSPACE, "one"), (WORKSPACE_B, "two")] {
        assert_eq!(
            call(
                &app,
                Method::POST,
                &servers_uri(workspace),
                Some(stdio_body(name)),
            )
            .await
            .status(),
            StatusCode::CREATED
        );
    }

    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/servers", None).await).await;
    assert_eq!(status, StatusCode::OK);
    // 形状是 `{servers, max_servers}`（前端 CatalogServerList），不是裸数组。
    let rows = body["servers"].as_array().expect("servers 必须是数组");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["workspace_id"], WORKSPACE);
    assert_eq!(rows[0]["name"], "one");
    assert_eq!(rows[0]["transport"], "stdio");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[0]["tools_count"], 0);
    assert_eq!(body["max_servers"], 20);
    // P2b：汇总行按前端 CatalogServer 带上了配置细节（与行一起回给编辑弹窗），
    // 同时保留 workspace_id 作为跨工作区的唯一身份。
    assert_eq!(rows[0]["command"], "npx");
    assert_eq!(rows[0]["args"][0], "-y");
    assert_eq!(rows[0]["env_refs"], json!([]));
    assert_eq!(rows[0]["header_refs"], json!([]));
    assert!(rows[0]["created_at"].is_string());
    assert!(rows[0]["updated_at"].is_string());
}

// ------------------------------------------------------------ 12. probe 503

#[tokio::test]
async fn probe_returns_503_sandbox_not_ready() {
    let app = roostbot_api::router(test_state());

    let (status, _, body) = json_body(
        call(
            &app,
            Method::POST,
            &format!("/api/v1/mcp/servers/probe?workspace_id={WORKSPACE}"),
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
                "code": "sandbox_not_ready",
                "workspace_id": WORKSPACE,
                "hint": "先启动工作区",
            }
        })
    );

    // 没带 workspace_id 时字段为 null，形状不漂移。
    let (status, _, body) =
        json_body(call(&app, Method::POST, "/api/v1/mcp/servers/probe", None).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"]["workspace_id"], Value::Null);
}

// ------------------------------------------------------------ 13. vault 的 workspace_id 可选

/// A5：`workspace_id` 从"必填"改成"可选"——前端的 4 条 vault 调用都不带它，
/// 带参数只为旧契约的形状兼容（只影响回显）。
#[tokio::test]
async fn vault_accepts_requests_with_and_without_workspace_id() {
    let app = roostbot_api::router(test_state());

    // 不带参数：200 + 前端读取的 `{secrets, remaining_slots}` 空列表。
    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/mcp/vault/secrets", None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "secrets": [], "remaining_slots": 50 }));

    // 带参数：仍然 200；每个 secret 会回显 workspace_id（这里没有 secret，只验状态）。
    let (status, _, body) = json_body(
        call(
            &app,
            Method::GET,
            &format!("/api/v1/mcp/vault/secrets?workspace_id={WORKSPACE}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["secrets"], json!([]));
}

//! 批次 12b 契约测试：插件 / 市场 / 页面插件 / 内容台 / 计费转发。
//!
//! 全部**离网**：`AppState::builder(settings, None)` 落到内存存储；集成配置
//! （console 地址 / 市场清单路径）用 `with_integrations` 注入；计费转发用一个
//! `127.0.0.1` 的假 console，`cargo test` 不碰数据库、真实网络与用户目录。
//!
//! 覆盖的验收点（规格 §5）：
//! - 非法清单 → 400 `invalid_manifest` 且给出字段；合法上传 → 201 且列表可见；
//! - 导出内容可直接再导入（round-trip）；
//! - `enabled=false` 的插件工具**不在** ToolSurface；启用后注册，
//!   高危权限的工具带审批标记；
//! - `sse-upgrades` → 501；市场缺文件 → 200 空列表；
//! - 页面插件启停、内容台 state 幂等、ops 写入 / 乐观 revision / 未知 op / 超限；
//! - 计费未配置 → 503，配置后转发并原样返回上游响应。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Router, routing::any};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http_body_util::BodyExt;
use roostbot_api::{AppState, plugin_tools, router};
use roostbot_core::{Env, Integrations, Settings};
use roostbot_store::is_high_risk_permission;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn test_settings(data_dir: &std::path::Path) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: data_dir.to_path_buf(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    /// 只为兜住 TempDir 的生命周期（字段名带下划线：不读它也不告警）。
    _dir: tempfile::TempDir,
    /// 市场静态清单路径（默认不存在 → 空目录）。
    marketplace: PathBuf,
    user: String,
}

impl Harness {
    /// printf：默认未配置 console、市场清单不存在。
    fn new() -> Self {
        Self::with_console(None)
    }

    fn with_console(console_base_url: Option<String>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let marketplace = dir.path().join("marketplace.json");
        let integrations = Integrations {
            console_base_url,
            marketplace_file: marketplace.clone(),
        };
        let state = AppState::builder(test_settings(dir.path()), None)
            .with_config_integrations(Arc::new(integrations))
            .build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
            marketplace,
            user: user_id(ALICE),
        }
    }

    /// 从内存存储里读回插件（工具面测试要看启用状态的**存储事实**）。
    async fn stored_plugins(&self) -> Vec<roostbot_store::Plugin> {
        self.state
            .stores
            .plugins
            .list_plugins(&self.user, 100)
            .await
            .expect("读插件列表")
    }
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Vec<u8>>,
    token: Option<&str>,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let body = body.map_or_else(Body::empty, Body::from);
    app.clone()
        .oneshot(builder.body(body).expect("合法请求"))
        .await
        .expect("请求不 panic")
}

async fn body_bytes(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes()
        .to_vec()
}

async fn body_json(response: Response) -> Value {
    let bytes = body_bytes(response).await;
    serde_json::from_slice(&bytes).unwrap_or_else(|err| {
        panic!(
            "响应不是 JSON（{err}）: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

// ------------------------------------------------------------ 清单夹具

/// 一个最小合法清单（`tools` 里的名字与权限由参数决定）。
fn manifest(name: &str, tools: &[&str], permissions: &[&str]) -> Value {
    let tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool,
                "description": "测试工具",
                "parameters": {"type": "object", "properties": {}}
            })
        })
        .collect();
    json!({
        "name": name,
        "version": "1.0.0",
        "description": "测试插件",
        "tools": tools,
        "commands": [],
        "permissions": permissions,
    })
}

fn raw(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("序列化清单")
}

fn upload_body(filename: &str, content: &[u8]) -> Value {
    json!({ "filename": filename, "content_base64": STANDARD.encode(content) })
}

async fn upload(app: &Router, value: &Value) -> Response {
    call(
        app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(raw(&upload_body("plugin.json", &raw(value)))),
        Some(ALICE),
    )
    .await
}

// ------------------------------------------------------------ 1. 清单校验

#[tokio::test]
async fn invalid_manifest_missing_field_names_it() {
    let h = Harness::new();
    let body = raw(&json!({"name": "market-brief", "tools": []}));
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(body),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "invalid_manifest");
    assert_eq!(detail["detail"]["field"], "version");
}

#[tokio::test]
async fn invalid_manifest_bad_name_is_rejected() {
    let h = Harness::new();
    for name in ["Market_Brief", "", "行情"] {
        let response = call(
            &h.app,
            Method::POST,
            "/api/v1/plugins",
            Some(raw(&manifest(name, &["run"], &[]))),
            Some(ALICE),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "name={name:?}");
        let detail = body_json(response).await;
        assert_eq!(detail["detail"]["code"], "invalid_manifest");
        assert_eq!(detail["detail"]["field"], "name");
    }
}

#[tokio::test]
async fn invalid_manifest_too_many_tools_is_rejected() {
    let h = Harness::new();
    let names: Vec<String> = (0..=roostbot_store::MAX_PLUGIN_TOOLS)
        .map(|index| format!("tool_{index}"))
        .collect();
    let borrowed: Vec<&str> = names.iter().map(String::as_str).collect();
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(raw(&manifest("many-tools", &borrowed, &[]))),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["field"], "tools");
}

#[tokio::test]
async fn invalid_manifest_unknown_field_is_not_ignored() {
    let h = Harness::new();
    let mut value = manifest("market-brief", &["run"], &[]);
    value["premissions"] = json!(["exec"]);
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(raw(&value)),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(
        detail["detail"]["field"], "premissions",
        "拼错的字段必须被指出，而不是静默忽略"
    );
}

#[tokio::test]
async fn oversized_manifest_is_400_with_manifest_field() {
    let h = Harness::new();
    let mut value = manifest("big", &["run"], &[]);
    // 参数 schema 里塞 300 KiB 描述，让整份清单超过 256 KiB。
    value["tools"][0]["parameters"] = json!({
        "type": "object",
        "description": "x".repeat(300 * 1024),
    });
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(raw(&value)),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "invalid_manifest");
    assert_eq!(detail["detail"]["field"], "manifest");
}

// ------------------------------------------------------------ 2. 上传 / 列表

#[tokio::test]
async fn upload_creates_plugin_and_list_shows_it() {
    let h = Harness::new();
    let value = manifest("market-brief", &["fetch_quote"], &["fs:read"]);
    let response = upload(&h.app, &value).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/api/v1/plugins/market-brief")
    );
    let created = body_json(response).await;
    assert_eq!(created["name"], "market-brief");
    assert_eq!(created["enabled"], true);
    assert_eq!(
        created["tools"][0]["tool_name"], "plugin__market-brief__fetch_quote",
        "工具面名字必须带插件前缀"
    );

    let listed =
        body_json(call(&h.app, Method::GET, "/api/v1/plugins", None, Some(ALICE)).await).await;
    assert_eq!(listed["plugins"].as_array().expect("数组").len(), 1);
    assert_eq!(listed["plugins"][0]["name"], "market-brief");
    assert_eq!(listed["next_cursor"], Value::Null);
}

#[tokio::test]
async fn upload_envelope_is_validated() {
    let h = Harness::new();
    // 缺 filename
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(raw(&json!({"content_base64": "e30="}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "invalid_upload"
    );

    // 坏 base64
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(raw(&json!({"filename": "a.json", "content_base64": "***"}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(response).await["detail"]["field"],
        "content_base64"
    );
}

#[tokio::test]
async fn upload_over_two_mib_is_413() {
    let h = Harness::new();
    let big = vec![b'a'; roostbot_store::MAX_UPLOAD_BYTES + 1];
    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/upload",
        Some(raw(&upload_body("big.json", &big))),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "upload_too_large"
    );
}

#[tokio::test]
async fn plugins_require_a_bearer_token() {
    let h = Harness::new();
    let response = call(&h.app, Method::GET, "/api/v1/plugins", None, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ------------------------------------------------------------ 3. 导出 round-trip

#[tokio::test]
async fn export_can_be_imported_again() {
    let h = Harness::new();
    let value = manifest("market-brief", &["fetch_quote", "run"], &["fs:read"]);
    assert_eq!(upload(&h.app, &value).await.status(), StatusCode::CREATED);

    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/plugins/market-brief/export",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("market-brief-1.0.0.json")),
        "导出必须带附件文件名"
    );
    let exported = body_bytes(response).await;

    // 卸载后把导出的字节原样再导入：必须 201，且形状一致。
    let deleted = call(
        &h.app,
        Method::DELETE,
        "/api/v1/plugins/market-brief",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let reimported = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins",
        Some(exported),
        Some(ALICE),
    )
    .await;
    assert_eq!(reimported.status(), StatusCode::CREATED);
    let view = body_json(reimported).await;
    assert_eq!(view["name"], "market-brief");
    assert_eq!(view["version"], "1.0.0");
    assert_eq!(view["tools"].as_array().expect("工具数组").len(), 2);
    assert_eq!(view["permissions"], json!(["fs:read"]));
}

#[tokio::test]
async fn update_rejects_name_mismatch_and_replaces_version() {
    let h = Harness::new();
    assert_eq!(
        upload(&h.app, &manifest("market-brief", &["run"], &[]))
            .await
            .status(),
        StatusCode::CREATED
    );

    // 路径名与清单名不一致 → 400 name_mismatch
    let mismatch = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update",
        Some(raw(&manifest("other-name", &["run"], &[]))),
        Some(ALICE),
    )
    .await;
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(mismatch).await["detail"]["code"], "name_mismatch");

    // 一致 → 换版本，enabled 保留
    let mut next = manifest("market-brief", &["run"], &["exec"]);
    next["version"] = json!("2.0.0");
    let updated = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/update",
        Some(raw(&next)),
        Some(ALICE),
    )
    .await;
    assert_eq!(updated.status(), StatusCode::OK);
    let view = body_json(updated).await;
    assert_eq!(view["version"], "2.0.0");
    assert_eq!(view["enabled"], true);
    assert_eq!(view["requires_approval"], true, "exec 是高危权限");
}

// ------------------------------------------------------------ 4. 工具面

#[tokio::test]
async fn disabled_plugin_tools_are_not_on_the_tool_surface() {
    let h = Harness::new();
    assert_eq!(
        upload(&h.app, &manifest("market-brief", &["run"], &["fs:read"]))
            .await
            .status(),
        StatusCode::CREATED
    );

    // 启用状态：工具在面上。
    let enabled_surface = plugin_tools::surface(&h.stored_plugins().await);
    assert_eq!(enabled_surface.len(), 1);
    assert!(enabled_surface.get("plugin__market-brief__run").is_some());

    let patched = call(
        &h.app,
        Method::PATCH,
        "/api/v1/plugins/market-brief/enabled",
        Some(raw(&json!({"enabled": false}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(patched.status(), StatusCode::OK);
    assert_eq!(body_json(patched).await["enabled"], false);

    // 停用状态：工具面里**没有**这个工具。
    let plugins = h.stored_plugins().await;
    assert_eq!(plugins.len(), 1);
    assert!(!plugins[0].enabled);
    let disabled_surface = plugin_tools::surface(&plugins);
    assert!(
        disabled_surface.is_empty(),
        "停用的插件工具不得注册进 ToolSurface"
    );
    assert!(disabled_surface.get("plugin__market-brief__run").is_none());
}

#[tokio::test]
async fn enabled_plugin_with_high_risk_permission_requires_approval() {
    let h = Harness::new();
    let risky = manifest("risky", &["exec_shell"], &["exec"]);
    assert_eq!(upload(&h.app, &risky).await.status(), StatusCode::CREATED);
    let safe = manifest("safe", &["read_note"], &["fs:read"]);
    assert_eq!(upload(&h.app, &safe).await.status(), StatusCode::CREATED);

    let surface = plugin_tools::surface(&h.stored_plugins().await);
    assert_eq!(surface.len(), 2);
    assert!(
        surface.requires_approval("plugin__risky__exec_shell"),
        "高危权限的插件工具必须带审批标记"
    );
    assert!(
        !surface.requires_approval("plugin__safe__read_note"),
        "只声明低危权限的工具不进审批"
    );
    assert!(is_high_risk_permission("exec"));

    // 响应里也要暴露这个标记（前端据此展示"需要审批"）。
    let view = body_json(
        call(
            &h.app,
            Method::GET,
            "/api/v1/plugins/risky",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(view["requires_approval"], true);
}

// ------------------------------------------------------------ 5. sse-upgrades

#[tokio::test]
async fn sse_upgrades_is_501_and_never_fakes_progress() {
    let h = Harness::new();
    assert_eq!(
        upload(&h.app, &manifest("market-brief", &["run"], &[]))
            .await
            .status(),
        StatusCode::CREATED
    );

    let response = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/market-brief/sse-upgrades",
        Some(b"{}".to_vec()),
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default(),
        "application/json",
        "未实现时不能改回 SSE（否则前端会等流）"
    );
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "upgrade_stream_unsupported");

    // 不存在的插件先 404（比 501 更准确）。
    let missing = call(
        &h.app,
        Method::POST,
        "/api/v1/plugins/nope/sse-upgrades",
        Some(b"{}".to_vec()),
        Some(ALICE),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------ 6. 市场

#[tokio::test]
async fn marketplace_without_file_is_an_empty_catalog() {
    let h = Harness::new();
    assert!(!h.marketplace.exists(), "夹具默认没有清单文件");
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/marketplace",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "空目录不是 503");
    let body = body_json(response).await;
    assert_eq!(body["plugins"], json!([]));
    assert_eq!(body["source"], "static");
}

#[tokio::test]
async fn marketplace_reads_the_static_file() {
    let h = Harness::new();
    std::fs::write(
        &h.marketplace,
        r#"[{"name":"market-brief","version":"1.0.0","description":"简报"}]"#.as_bytes(),
    )
    .expect("写市场清单");
    let body = body_json(
        call(
            &h.app,
            Method::GET,
            "/api/v1/marketplace",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(body["plugins"][0]["name"], "market-brief");
    assert_eq!(body["plugins"][0]["version"], "1.0.0");
}

#[tokio::test]
async fn broken_marketplace_file_is_500_not_an_empty_catalog() {
    let h = Harness::new();
    std::fs::write(&h.marketplace, b"{not json").expect("写坏清单");
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/marketplace",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "marketplace_invalid"
    );
}

// ------------------------------------------------------------ 7. 页面插件

#[tokio::test]
async fn page_plugins_toggle_and_config_are_upserted() {
    let h = Harness::new();
    let created = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({"enabled": true}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let created = body_json(created).await;
    assert_eq!(created["plugin_id"], "content-desk");
    assert_eq!(created["enabled"], true);
    assert_eq!(created["config"], json!({}));

    let listed = body_json(
        call(
            &h.app,
            Method::GET,
            "/api/v1/page-plugins",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(listed["page_plugins"].as_array().expect("数组").len(), 1);

    // 只改 config：enabled 保持不变（省略 ≠ 关闭）。
    let patched = body_json(
        call(
            &h.app,
            Method::PATCH,
            "/api/v1/page-plugins/content-desk",
            Some(raw(&json!({"config": {"layout": "wide"}}))),
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(patched["enabled"], true);
    assert_eq!(patched["config"], json!({"layout": "wide"}));

    let disabled = body_json(
        call(
            &h.app,
            Method::PATCH,
            "/api/v1/page-plugins/content-desk",
            Some(raw(&json!({"enabled": false}))),
            Some(ALICE),
        )
        .await,
    )
    .await;
    assert_eq!(disabled["enabled"], false);
}

#[tokio::test]
async fn page_plugins_reject_empty_or_malformed_patches() {
    let h = Harness::new();
    let empty = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(empty).await["detail"]["code"],
        "invalid_page_plugin_patch"
    );

    let bad_config = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/content-desk",
        Some(raw(&json!({"config": [1, 2]}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(bad_config.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_config).await["detail"]["code"],
        "invalid_config"
    );

    let bad_id = call(
        &h.app,
        Method::PATCH,
        "/api/v1/page-plugins/Bad_Id",
        Some(raw(&json!({"enabled": true}))),
        Some(ALICE),
    )
    .await;
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(bad_id).await["detail"]["code"],
        "invalid_plugin_id"
    );
}

// ------------------------------------------------------------ 8. 内容台

/// 默认文档（dsalpha `_default_state`）。
fn assert_default_state(state: &Value) {
    assert_eq!(state["version"], 1);
    assert_eq!(state["items"], json!([]));
    assert_eq!(state["metrics"], json!([]));
    assert_eq!(state["styles"][0]["id"], "style-default");
    assert_eq!(state["activeStyleId"], "style-default");
}

async fn post_ops(app: &Router, body: &Value) -> Response {
    call(
        app,
        Method::POST,
        "/api/v1/content-desk/ops",
        Some(raw(body)),
        Some(ALICE),
    )
    .await
}

async fn read_desk(app: &Router) -> Value {
    body_json(
        call(
            app,
            Method::GET,
            "/api/v1/content-desk/state",
            None,
            Some(ALICE),
        )
        .await,
    )
    .await
}

#[tokio::test]
async fn content_desk_state_starts_from_the_default_document() {
    let h = Harness::new();
    let first = read_desk(&h.app).await;
    assert_eq!(first["revision"], 0);
    assert_default_state(&first["state"]);

    let second = read_desk(&h.app).await;
    assert_eq!(first, second, "重复读取必须幂等（单行，不新建也不改时间）");
}

#[tokio::test]
async fn content_desk_add_item_writes_through_the_op_vocabulary() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [{"op": "add_item", "title": "行情周报", "body": "正文", "kind": "topic"}],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let written = body_json(response).await;
    assert_eq!(written["revision"], 1);
    let items = written["state"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "行情周报");
    assert_eq!(items[0]["kind"], "topic");
    assert!(
        items[0]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("it_")),
        "新条目要有 id"
    );

    // 写进去的东西能被下一次 GET 读到（revision 也持久化）。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 1);
    assert_eq!(read["state"]["items"], written["state"]["items"]);
}

#[tokio::test]
async fn content_desk_accepts_a_single_op_object() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({"revision": 0, "op": "add_item", "title": "单条"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let written = body_json(response).await;
    assert_eq!(written["revision"], 1);
    assert_eq!(
        written["state"]["items"].as_array().expect("items").len(),
        1
    );
}

#[tokio::test]
async fn content_desk_stale_revision_is_a_409() {
    let h = Harness::new();
    let first = post_ops(
        &h.app,
        &json!({"revision": 0, "ops": [{"op": "add_item", "title": "先写的"}]}),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(body_json(first).await["revision"], 1);

    let stale = post_ops(
        &h.app,
        &json!({"revision": 0, "ops": [{"op": "add_item", "title": "过时的"}]}),
    )
    .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let detail = body_json(stale).await;
    assert_eq!(detail["detail"]["code"], "revision_conflict");
    assert_eq!(detail["detail"]["current"], 1);

    // 409 不落库：库里仍是第一次写入的 revision / 状态。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 1);
    assert_eq!(read["state"]["items"].as_array().expect("items").len(), 1);
}

#[tokio::test]
async fn content_desk_unknown_ops_are_400_with_the_seven_known_ops() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [
                {"op": "add_item", "title": "先应用的"},
                {"op": "generate", "payload": {"topic": "行情"}}
            ],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "unsupported_op");
    assert_eq!(detail["detail"]["op"], "generate");
    let known = detail["detail"]["known_ops"].as_array().expect("known_ops");
    assert_eq!(known.len(), 7);
    for op in [
        "add_item",
        "update_item",
        "delete_item",
        "add_style",
        "set_active_style",
        "add_metric",
        "delete_metric",
    ] {
        assert!(
            known.iter().any(|known| known.as_str() == Some(op)),
            "已知 op 里缺 {op}"
        );
    }

    // 校验在应用之前：整批都不写。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 0);
    assert_default_state(&read["state"]);
}

#[tokio::test]
async fn content_desk_state_over_512_kb_is_a_413() {
    let h = Harness::new();
    let response = post_ops(
        &h.app,
        &json!({
            "revision": 0,
            "ops": [{
                "op": "add_item",
                "title": "太大",
                "draft": {"blob": "x".repeat(600_000)},
            }],
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "state_too_large");
    assert_eq!(detail["detail"]["limit_bytes"], 512_000);

    // 超限不落库。
    let read = read_desk(&h.app).await;
    assert_eq!(read["revision"], 0);
    assert_default_state(&read["state"]);
}

// ------------------------------------------------------------ 9. 计费转发

/// 假 console：返回固定原始字节，记录被打了多少次。
#[derive(Clone)]
struct FakeConsoleState {
    hits: Arc<AtomicUsize>,
    body: &'static str,
    status: StatusCode,
}

struct FakeConsole {
    base_url: String,
    hits: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeConsole {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn console_handler(State(state): State<FakeConsoleState>) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    let mut response = Response::new(Body::from(state.body));
    *response.status_mut() = state.status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

async fn spawn_console(body: &'static str, status: StatusCode) -> FakeConsole {
    let hits = Arc::new(AtomicUsize::new(0));
    let state = FakeConsoleState {
        hits: hits.clone(),
        body,
        status,
    };
    let app = Router::new()
        .fallback(any(console_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 console");
    let addr = listener.local_addr().expect("读地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假 console 启动");
    });
    FakeConsole {
        base_url: format!("http://{addr}"),
        hits,
        task,
    }
}

#[tokio::test]
async fn billing_unconfigured_is_503() {
    let h = Harness::new();
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "console_unconfigured");
}

#[tokio::test]
async fn billing_forwards_the_console_response_verbatim() {
    const UPSTREAM: &str = r#"{"balance":12.5,"currency":"USD","plan":{"name":"pro","seats":3}}"#;
    let console = spawn_console(UPSTREAM, StatusCode::OK).await;
    let h = Harness::with_console(Some(console.base_url.clone()));

    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json; charset=utf-8"),
        "内容类型也要转发"
    );
    let bytes = body_bytes(response).await;
    assert_eq!(
        String::from_utf8_lossy(&bytes),
        UPSTREAM,
        "响应体必须逐字节原样返回（不重新序列化）"
    );
    assert_eq!(console.hits.load(Ordering::SeqCst), 1, "只打一次上游");
}

#[tokio::test]
async fn billing_passes_upstream_errors_through() {
    let console = spawn_console(r#"{"detail":"token expired"}"#, StatusCode::UNAUTHORIZED).await;
    let h = Harness::with_console(Some(console.base_url.clone()));
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "上游 4xx 是上游的回答，不是本服务的故障"
    );
    assert_eq!(
        String::from_utf8_lossy(&body_bytes(response).await),
        r#"{"detail":"token expired"}"#
    );
}

#[tokio::test]
async fn billing_unreachable_console_is_502() {
    // 用一个还没监听就被关掉的端口：指向 127.0.0.1:1（连接必被拒绝）。
    let h = Harness::with_console(Some("http://127.0.0.1:1".to_owned()));
    let response = call(
        &h.app,
        Method::GET,
        "/api/v1/billing/roost",
        None,
        Some(ALICE),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "console_unavailable"
    );
}

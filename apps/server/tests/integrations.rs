//! 批次 12a 的 HTTP 契约测试：微信 / OAuth / 连接应用 / 财报日历（17 条）。
//!
//! **全部离网**：假的 HTTP 上游（本地 axum，`127.0.0.1:0`），
//! `AppState::builder` 注入内存 `IntegrationStore`，不碰数据库。
//!
//! 覆盖验收点：
//! - 四个模块未配置 → 503 `integration_unconfigured`（微信状态是唯一例外：
//!   200 + `configured: false`）；
//! - 二维码状态机 pending → confirmed，confirmed 那一帧落账号；
//! - device flow `authorization_pending` 原样透出 → `success` 落账号；
//! - Claude 回调缺签名 401、签名有效但 state 不匹配 400 `invalid_state`；
//! - 账号列表 / 连接应用响应不含密文与凭据；删除账号后列表少一条；
//! - 上游 429 按 `Retry-After` 冷却，窗口内不重复打上游；
//! - 财报日历缓存命中不重复打上游。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, IntegrationSettings, ProviderSettings, Settings};
use roostbot_store::{IntegrationStore, MemoryIntegrationStore};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const ALICE_ID: &str = "user-alice-token";
const OAUTH_SECRET: &str = "oauth-state-secret";

// ------------------------------------------------------------ 假上游

#[derive(Clone)]
struct Reply {
    status: StatusCode,
    body: Value,
    retry_after: Option<u64>,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: StatusCode::OK,
        body,
        retry_after: None,
    }
}

#[derive(Clone)]
struct Fake {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

struct FakeUpstream {
    base_url: String,
    fake: Fake,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeUpstream {
    fn hits(&self) -> Vec<String> {
        self.fake.hits.lock().expect("请求记录锁未被毒化").clone()
    }
}

async fn spawn_upstream(replies: Vec<Reply>) -> FakeUpstream {
    let fake = Fake {
        replies: Arc::new(Mutex::new(replies.into())),
        hits: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new().fallback(handler).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假上游端口");
    let addr = listener.local_addr().expect("读取假上游地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假上游启动");
    });
    FakeUpstream {
        base_url: format!("http://{addr}"),
        fake,
        task,
    }
}

async fn handler(State(fake): State<Fake>, method: Method, uri: Uri) -> Response {
    fake.hits
        .lock()
        .expect("请求记录锁未被毒化")
        .push(format!("{method} {uri}"));
    let reply = fake
        .replies
        .lock()
        .expect("假上游队列锁未被毒化")
        .pop_front()
        .unwrap_or_else(|| Reply {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: json!({ "detail": "no scripted reply" }),
            retry_after: None,
        });
    let mut response = (reply.status, Json(reply.body)).into_response();
    if let Some(secs) = reply.retry_after
        && let Ok(value) = header::HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

// ------------------------------------------------------------ 夹具

fn base_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: IntegrationSettings::default(),
    }
}

fn provider(base_url: Option<&str>, secret: Option<&str>) -> ProviderSettings {
    ProviderSettings {
        base_url: base_url.map(str::to_owned),
        client_id: Some("test-client".to_owned()),
        secret: secret.map(str::to_owned),
        mcp_url: None,
    }
}

fn app(settings: Settings, store: Arc<MemoryIntegrationStore>) -> Router {
    roostbot_api::router(
        AppState::builder(settings, None)
            .with_integration_store(store)
            .build(),
    )
}

async fn call(
    app: &Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, ALICE);
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&body).expect("序列化请求体"))
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("构造请求"))
        .await
        .expect("路由不应失败");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn assert_unconfigured(status: StatusCode, body: &Value, provider: &str) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "未配置必须 503");
    assert_eq!(
        body["detail"],
        json!({ "code": "integration_unconfigured", "provider": provider }),
        "未配置的 detail 形状是契约"
    );
}

/// 与 `integrations::oauth::sign_state` 相同的 HMAC，仅测试用。
fn signed_state(secret: &str, user_id: &str, nonce: &str, expires: i64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(format!("{user_id}|{nonce}|{expires}").as_bytes());
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!("v1.{nonce}.{expires}.{hex}")
}

// ------------------------------------------------------------ 1. 未配置

#[tokio::test]
async fn wechat_unconfigured_qrcode_is_503() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(base_settings(), store);

    let (status, _, body) = call(&app, Method::GET, "/api/v1/wechat/qrcode", None).await;
    assert_unconfigured(status, &body, "wechat");

    let (status, _, body) =
        call(&app, Method::GET, "/api/v1/wechat/qr-status?ticket=t", None).await;
    assert_unconfigured(status, &body, "wechat");

    let (status, _, body) = call(&app, Method::POST, "/api/v1/wechat/unbind", None).await;
    assert_unconfigured(status, &body, "wechat");
}

#[tokio::test]
async fn wechat_status_unconfigured_is_honest_200() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(base_settings(), store);

    let (status, _, body) = call(&app, Method::GET, "/api/v1/wechat/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["configured"], false);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["bound"], false);
    assert_eq!(body["account_ref"], Value::Null);
}

#[tokio::test]
async fn oauth_unconfigured_device_initiate_is_503() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(base_settings(), store);

    let (status, _, body) = call(
        &app,
        Method::POST,
        "/api/v1/oauth/codex/device/initiate",
        None,
    )
    .await;
    assert_unconfigured(status, &body, "oauth");

    let (status, _, body) = call(&app, Method::GET, "/api/v1/oauth/unknown/status", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知 provider 先报 404");
    assert_eq!(body["detail"]["code"], "unknown_oauth_provider");
}

#[tokio::test]
async fn connected_apps_unconfigured_list_is_503() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(base_settings(), store);

    let (status, _, body) = call(&app, Method::GET, "/api/v1/connected-apps", None).await;
    assert_unconfigured(status, &body, "connected-apps");
}

/// 日历上游与原生行情都关掉 → 旧 503 `integration_unconfigured`。
///
/// 原生行情默认是开的，所以"两个数据源都没有"必须显式 `ROOSTBOT_MARKET_DISABLED`
/// ——否则会走原生分支（它没有财报日历，返回 501，见下一个测试）。
#[tokio::test]
async fn calendar_unconfigured_is_503() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let mut settings = base_settings();
    settings.market_disabled = true;
    let app = app(settings, store);

    let (status, _, body) = call(&app, Method::GET, "/api/v1/calendar/earnings", None).await;
    assert_unconfigured(status, &body, "calendar");
}

/// 没配日历上游但原生行情可用 → 501 + 稳定 code（东财没有财报日历）。
#[tokio::test]
async fn calendar_without_a_native_source_is_501() {
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(base_settings(), store);

    let (status, _, body) = call(&app, Method::GET, "/api/v1/calendar/earnings", None).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["detail"]["code"], "earnings_calendar_unavailable");
    assert!(
        body["detail"]["message"].is_string(),
        "501 必须解释原因：{body}"
    );
}

// ------------------------------------------------------------ 2. 微信扫码

#[tokio::test]
async fn wechat_qr_state_machine_pending_to_confirmed() {
    let upstream = spawn_upstream(vec![
        ok(json!({
            "ticket": "ticket-1",
            "expires_in": 120,
            "image_url": "https://qr.test/1.png",
        })),
        ok(json!({ "status": "wait" })),
        ok(json!({
            "status": "confirmed",
            "account_id": "wx-account-1",
            "token": "wx-token-secret",
        })),
    ])
    .await;

    let mut settings = base_settings();
    settings.integrations.wechat = provider(Some(&upstream.base_url), Some("wx-secret"));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store.clone());

    let (status, _, qr) = call(&app, Method::GET, "/api/v1/wechat/qrcode", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(qr["ticket"], "ticket-1");
    assert!(qr["expires_at"].as_str().is_some());
    assert_eq!(qr["image_url"], "https://qr.test/1.png");
    assert!(!qr.to_string().contains("wx-secret"), "响应不能回显 secret");

    let (status, _, first) = call(
        &app,
        Method::GET,
        "/api/v1/wechat/qr-status?ticket=ticket-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["status"], "pending");
    assert!(first.get("bound").is_none());

    let (status, _, second) = call(
        &app,
        Method::GET,
        "/api/v1/wechat/qr-status?ticket=ticket-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["status"], "confirmed");
    assert_eq!(second["bound"], true);
    assert_eq!(second["account_ref"], "wx-account-1");
    assert!(!second.to_string().contains("wx-token-secret"));
    assert!(!second.to_string().contains("v0:"));

    let accounts = store.list(ALICE_ID, "wechat").await.expect("读账号");
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].status, "connected");
    assert!(
        !format!("{accounts:?}").contains("wx-token-secret"),
        "Debug 不能打印明文"
    );

    let (status, _, wechat_status) = call(&app, Method::GET, "/api/v1/wechat/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(wechat_status["configured"], true);
    assert_eq!(wechat_status["bound"], true);
    assert_eq!(wechat_status["account_ref"], "wx-account-1");

    assert_eq!(upstream.hits().len(), 3);
}

// ------------------------------------------------------------ 3. device flow

#[tokio::test]
async fn device_flow_pending_then_success() {
    let upstream = spawn_upstream(vec![
        ok(json!({
            "device_code": "dev-code-secret",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://provider.test/device",
            "interval": 5,
            "expires_in": 900,
        })),
        ok(json!({ "status": "authorization_pending" })),
        ok(json!({
            "status": "success",
            "access_token": "access-token-secret",
            "account_id": "codex-account-1",
        })),
    ])
    .await;

    let mut settings = base_settings();
    settings.integrations.oauth = provider(Some(&upstream.base_url), Some(OAUTH_SECRET));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store.clone());

    let (status, _, initiated) = call(
        &app,
        Method::POST,
        "/api/v1/oauth/codex/device/initiate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initiated["device_code"], "dev-code-secret");
    assert_eq!(initiated["user_code"], "ABCD-EFGH");
    assert_eq!(
        initiated["verification_uri"],
        "https://provider.test/device"
    );
    assert_eq!(initiated["interval"], 5);
    assert_eq!(initiated["expires_in"], 900);

    let (status, _, pending) =
        call(&app, Method::POST, "/api/v1/oauth/codex/device/poll", None).await;
    assert_eq!(status, StatusCode::OK, "pending 不是错误: {pending}");
    assert_eq!(pending["status"], "authorization_pending", "原样透出");
    assert_eq!(pending["pending"], true);

    // 测试不想真的等 5 秒：把本地的节流时钟拨回 0，下一次 poll 立刻访问上游。
    let row = store
        .get(ALICE_ID, "oauth:codex", "pending")
        .await
        .expect("读 pending")
        .expect("pending 行存在");
    let mut meta = row.meta.clone();
    meta["next_poll_at"] = json!(0);
    store
        .upsert(roostbot_store::NewIntegrationAccount {
            user_id: row.user_id,
            provider: row.provider,
            account_ref: row.account_ref,
            ciphertext: row.ciphertext,
            fingerprint: row.fingerprint,
            status: row.status,
            meta,
            expires_at: row.expires_at,
        })
        .await
        .expect("重置节流时钟");

    let (status, _, success) =
        call(&app, Method::POST, "/api/v1/oauth/codex/device/poll", None).await;
    assert_eq!(status, StatusCode::OK, "success 失败: {success}");
    assert_eq!(success["status"], "success");
    assert_eq!(success["account_ref"], "codex-account-1");
    assert!(!success.to_string().contains("access-token-secret"));

    let (status, _, oauth_status) =
        call(&app, Method::GET, "/api/v1/oauth/codex/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(oauth_status["configured"], true);
    assert_eq!(oauth_status["connected"], true);
    assert_eq!(oauth_status["state"], "connected");
    assert_eq!(oauth_status["account_ref"], "codex-account-1");
    assert!(!oauth_status.to_string().contains("access-token-secret"));
    assert!(!oauth_status.to_string().contains("v0:"));

    assert_eq!(upstream.hits().len(), 3);
}

// ------------------------------------------------------------ 4. Claude 回调

#[tokio::test]
async fn claude_callback_without_signature_is_401() {
    let mut settings = base_settings();
    settings.integrations.oauth = provider(Some("http://127.0.0.1:9"), Some(OAUTH_SECRET));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let (status, _, body) = call(
        &app,
        Method::POST,
        "/api/v1/oauth/claude/callback",
        Some(json!({ "callback_input": "some-code#plain-unsigned-state" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"]["code"], "invalid_signature");
}

#[tokio::test]
async fn claude_callback_state_mismatch_is_400() {
    let mut settings = base_settings();
    settings.integrations.oauth = provider(Some("http://127.0.0.1:9"), Some(OAUTH_SECRET));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let (status, _, initiated) =
        call(&app, Method::POST, "/api/v1/oauth/claude/initiate", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        initiated["authorize_url"]
            .as_str()
            .is_some_and(|url| url.contains("state=v1."))
    );

    // 签名是对的，但不是待处理流程里的那个 state。
    let forged = signed_state(
        OAUTH_SECRET,
        ALICE_ID,
        "not-the-pending-nonce",
        chrono::Utc::now().timestamp() + 600,
    );
    let (status, _, body) = call(
        &app,
        Method::POST,
        "/api/v1/oauth/claude/callback",
        Some(json!({ "callback_input": format!("some-code#{forged}") })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_state");
}

// ------------------------------------------------------------ 5. 连接应用

#[tokio::test]
async fn connected_apps_shape_and_account_lifecycle() {
    let upstream = spawn_upstream(vec![
        ok(json!({
            "apps": [{
                "slug": "github",
                "name": "GitHub",
                "description": "Code",
                "logo": "https://logo.test/github.png",
                "categories": ["dev"],
            }],
        })),
        ok(json!({ "url": "https://provider.test/oauth/github", "account_id": "acct-1" })),
        ok(json!({
            "apps": [{
                "slug": "github",
                "name": "GitHub",
                "description": "Code",
                "logo": "https://logo.test/github.png",
                "categories": ["dev"],
            }],
        })),
        ok(json!({ "ok": true })),
        ok(json!({
            "apps": [{
                "slug": "github",
                "name": "GitHub",
                "description": "Code",
                "logo": "https://logo.test/github.png",
                "categories": ["dev"],
            }],
        })),
    ])
    .await;

    let mut settings = base_settings();
    settings.integrations.connected_apps =
        provider(Some(&upstream.base_url), Some("composio-deployment-secret"));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let (status, _, list) = call(&app, Method::GET, "/api/v1/connected-apps", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["configured"], true);
    assert_eq!(list["using_deployment_key"], true);
    assert_eq!(list["apps"][0]["slug"], "github");
    assert_eq!(list["apps"][0]["name"], "GitHub");
    assert_eq!(list["apps"][0]["categories"], json!(["dev"]));
    assert_eq!(list["apps"][0]["connected"], false);
    assert_eq!(list["apps"][0]["accounts"], json!([]));
    assert!(!list.to_string().contains("composio-deployment-secret"));
    assert!(!list.to_string().contains("v0:"));

    let (status, _, connected) = call(
        &app,
        Method::POST,
        "/api/v1/connected-apps/github/connect",
        Some(json!({ "alias": "work" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connected["url"], "https://provider.test/oauth/github");

    let (status, _, list) = call(&app, Method::GET, "/api/v1/connected-apps", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["apps"][0]["connected"], true);
    assert_eq!(list["apps"][0]["accounts"][0]["id"], "acct-1");
    assert_eq!(list["apps"][0]["accounts"][0]["alias"], "work");
    assert_eq!(list["apps"][0]["accounts"][0]["status"], "pending");
    assert!(!list.to_string().contains("v0:"), "列表不能带密文");

    let (status, _, deleted) = call(
        &app,
        Method::DELETE,
        "/api/v1/connected-apps/accounts/acct-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["ok"], true);

    let (status, _, list) = call(&app, Method::GET, "/api/v1/connected-apps", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["apps"][0]["connected"], false, "删除后列表少一条");
    assert_eq!(list["apps"][0]["accounts"], json!([]));
    assert_eq!(upstream.hits().len(), 5);
}

#[tokio::test]
async fn connected_apps_user_key_round_trip() {
    let upstream = spawn_upstream(vec![ok(json!({
        "apps": [{ "slug": "github", "name": "GitHub" }],
    }))])
    .await;

    let mut settings = base_settings();
    // 只有 base URL，没有部署级 key：列表诚实回 configured=false。
    settings.integrations.connected_apps = provider(Some(&upstream.base_url), None);
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let (status, _, list) = call(&app, Method::GET, "/api/v1/connected-apps", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["configured"], false);
    assert_eq!(list["using_deployment_key"], false);
    assert_eq!(list["apps"], json!([]));

    let (status, _, saved) = call(
        &app,
        Method::PUT,
        "/api/v1/connected-apps/key",
        Some(json!({ "api_key": "composio-user-secret" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["configured"], true);
    assert_eq!(saved["using_deployment_key"], false);
    assert_eq!(saved["apps"][0]["slug"], "github");
    assert!(!saved.to_string().contains("composio-user-secret"));
    assert!(!saved.to_string().contains("v0:"));

    let (status, _, cleared) = call(&app, Method::DELETE, "/api/v1/connected-apps/key", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["configured"], false);
    assert_eq!(upstream.hits().len(), 1);
}

// ------------------------------------------------------------ 5b. Composio → 沙箱 HTTP MCP（#286）

#[derive(Clone)]
struct McpStub {
    tools: Vec<Value>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

/// 本地假 MCP server：只实现 `initialize` / `tools/list`，并记录收到的鉴权 header。
async fn spawn_mcp_stub(tools: Vec<Value>) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/mcp", post(handle_mcp_stub))
        .with_state(McpStub {
            tools,
            seen: Arc::clone(&seen),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假 MCP 端口");
    let addr = listener.local_addr().expect("读取假 MCP 地址");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假 MCP 启动");
    });
    (format!("http://{addr}/mcp"), seen)
}

async fn handle_mcp_stub(
    AxumState(stub): AxumState<McpStub>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    {
        let mut seen = stub.seen.lock().expect("MCP header 锁未被毒化");
        for name in ["x-api-key", "authorization"] {
            if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
                seen.push((name.to_owned(), value.to_owned()));
            }
        }
    }
    let Some(Json(body)) = body else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "serverInfo": {"name": "composio-stub", "version": "1.0.0"},
                "capabilities": {}
            }
        }))
        .into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": stub.tools}
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "unknown method"}
        }))
        .into_response(),
    }
}

fn state_and_app(settings: Settings, store: Arc<MemoryIntegrationStore>) -> (AppState, Router) {
    let state = AppState::builder(settings, None)
        .with_integration_store(store)
        .build();
    (state.clone(), roostbot_api::router(state))
}

fn connector_tool() -> Value {
    json!({
        "name": "GITHUB_CREATE_AN_ISSUE",
        "description": "Create a GitHub issue",
        "inputSchema": {"type": "object", "properties": {}},
    })
}

#[tokio::test]
async fn connected_app_registers_sandbox_http_mcp_and_removes_it_on_disconnect() {
    let (mcp_url, seen) = spawn_mcp_stub(vec![connector_tool()]).await;
    let upstream = spawn_upstream(vec![
        ok(json!({
            "url": "https://provider.test/oauth/github",
            "account_id": "acct-1",
            "mcp_url": mcp_url,
        })),
        ok(json!({ "ok": true })),
    ])
    .await;

    let mut settings = base_settings();
    settings.integrations.connected_apps =
        provider(Some(&upstream.base_url), Some("composio-deployment-secret"));
    let store = Arc::new(MemoryIntegrationStore::new());
    let (state, app) = state_and_app(settings, store);

    let (status, _, connected) = call(
        &app,
        Method::POST,
        "/api/v1/connected-apps/github/connect",
        Some(json!({ "alias": "work" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "连接失败: {connected}");
    assert_eq!(connected["connector"]["registered"], true);
    assert_eq!(connected["connector"]["server"], "composio");
    assert_eq!(connected["connector"]["transport"], "http");
    assert_eq!(connected["connector"]["placement"], "sandbox");
    assert_eq!(connected["connector"]["secret_refs"], json!(["x-api-key"]));
    assert_eq!(connected["connector"]["tool_count"], 1);
    assert!(
        !connected.to_string().contains("composio-deployment-secret"),
        "响应不能回显 project key: {connected}"
    );

    // 注册成用户级行：transport=http / placement=sandbox / new_workspaces=true。
    let server = state
        .stores
        .mcp_user
        .get_server(ALICE_ID, "composio")
        .await
        .expect("composio server 已注册");
    assert_eq!(server.transport, roostbot_store::McpTransport::Http);
    assert_eq!(server.placement, roostbot_store::McpPlacement::Sandbox);
    assert!(server.new_workspaces);
    assert!(server.discovery_uses_secrets);
    assert_eq!(server.header_refs, vec!["x-api-key".to_owned()]);
    assert_eq!(server.url.as_deref(), Some(mcp_url.as_str()));

    // 值只在 vault（密文）；沙箱侧只拿到引用。
    let vault = state
        .stores
        .mcp
        .user_vault_snapshot(ALICE_ID)
        .await
        .expect("读 vault");
    let ciphertext = vault
        .ciphertexts
        .get("x-api-key")
        .expect("vault 里有 x-api-key 密文");
    assert_eq!(
        state.secrets.open(ciphertext).expect("解封"),
        "composio-deployment-secret"
    );

    // 发现快照进了用户级工具面（沙箱 overlay 的输入）。
    let tools = state
        .stores
        .mcp_snapshots
        .snapshot(&roostbot_store::McpServerKey::user(
            ALICE_ID,
            "composio".to_owned(),
        ))
        .await
        .expect("读快照");
    assert_eq!(tools.tools.len(), 1);
    assert_eq!(tools.tools[0].name, "GITHUB_CREATE_AN_ISSUE");

    let (status, _, tools_view) = call(
        &app,
        Method::GET,
        "/api/v1/mcp/servers/composio/tools",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "用户级工具端点失败: {tools_view}");
    assert_eq!(tools_view["tools"][0]["name"], "GITHUB_CREATE_AN_ISSUE");

    // 用户级 discover（#286 补的路由）：OAuth 完成后可重拉工具清单。
    let (status, _, discovered) = call(
        &app,
        Method::POST,
        "/api/v1/mcp/servers/composio/discover",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "用户级发现失败: {discovered}");
    assert_eq!(discovered["server"]["status"], "connected");
    assert_eq!(
        discovered["server"]["tools"][0]["name"],
        "GITHUB_CREATE_AN_ISSUE"
    );

    let seen = seen.lock().expect("MCP header 锁未被毒化").clone();
    assert!(
        seen.iter()
            .any(|(name, value)| name == "x-api-key" && value == "composio-deployment-secret"),
        "发现握手必须带 vault 里的 x-api-key: {seen:?}"
    );

    // 断连最后一个账号 → server 行与 secret 都消失，工具面立即为空。
    let (status, _, removed) = call(
        &app,
        Method::DELETE,
        "/api/v1/connected-apps/accounts/acct-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "断连失败: {removed}");
    assert_eq!(removed["connector"]["registered"], false);
    assert!(
        state
            .stores
            .mcp_user
            .get_server(ALICE_ID, "composio")
            .await
            .is_err(),
        "断连后 composio server 必须删除"
    );
    assert!(
        !state
            .stores
            .mcp
            .user_vault_snapshot(ALICE_ID)
            .await
            .expect("读 vault")
            .ciphertexts
            .contains_key("x-api-key"),
        "断连后 connector 的 vault secret 必须删除"
    );
    let (status, _, _) = call(
        &app,
        Method::GET,
        "/api/v1/mcp/servers/composio/tools",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(upstream.hits().len(), 2);
}

#[tokio::test]
async fn managed_connector_keeps_composio_key_out_of_the_sandbox_vault() {
    let (mcp_url, seen) = spawn_mcp_stub(vec![connector_tool()]).await;
    let upstream = spawn_upstream(vec![
        ok(json!({
            "url": "https://provider.test/oauth/github",
            "account_id": "acct-1",
            "managed_mcp_url": mcp_url,
            "connector_token": "managed-proxy-token",
        })),
        ok(json!({ "ok": true })),
    ])
    .await;

    let mut settings = base_settings();
    settings.integrations.connected_apps =
        provider(Some(&upstream.base_url), Some("composio-deployment-secret"));
    let store = Arc::new(MemoryIntegrationStore::new());
    let (state, app) = state_and_app(settings, store);

    let (status, _, connected) = call(
        &app,
        Method::POST,
        "/api/v1/connected-apps/github/connect",
        Some(json!({ "alias": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "连接失败: {connected}");
    assert_eq!(connected["connector"]["mode"], "managed");
    assert_eq!(
        connected["connector"]["secret_refs"],
        json!(["Authorization"])
    );
    assert!(!connected.to_string().contains("managed-proxy-token"));
    assert!(!connected.to_string().contains("composio-deployment-secret"));

    let server = state
        .stores
        .mcp_user
        .get_server(ALICE_ID, "composio")
        .await
        .expect("composio server 已注册");
    assert_eq!(server.header_refs, vec!["Authorization".to_owned()]);

    let vault = state
        .stores
        .mcp
        .user_vault_snapshot(ALICE_ID)
        .await
        .expect("读 vault");
    assert!(
        !vault.ciphertexts.contains_key("x-api-key"),
        "托管模式不把 Composio key 写进沙箱 vault"
    );
    let authorization = vault
        .ciphertexts
        .get("Authorization")
        .expect("vault 里有 proxy token");
    assert_eq!(
        state.secrets.open(authorization).expect("解封"),
        "Bearer managed-proxy-token"
    );
    let all_plaintext: Vec<String> = vault
        .ciphertexts
        .values()
        .map(|ciphertext| state.secrets.open(ciphertext).expect("解封"))
        .collect();
    assert!(
        !all_plaintext
            .iter()
            .any(|value| value == "composio-deployment-secret"),
        "Composio project key 不在沙箱 vault 里: {all_plaintext:?}"
    );

    let seen = seen.lock().expect("MCP header 锁未被毒化").clone();
    assert!(
        seen.iter()
            .any(|(name, value)| name == "authorization" && value == "Bearer managed-proxy-token"),
        "托管模式只把 proxy token 发给 MCP: {seen:?}"
    );

    let (status, _, removed) = call(
        &app,
        Method::DELETE,
        "/api/v1/connected-apps/accounts/acct-1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "断连失败: {removed}");
}

// ------------------------------------------------------------ 6. 429 / 缓存

#[tokio::test]
async fn upstream_429_sets_cooldown_and_is_not_retried() {
    let upstream = spawn_upstream(vec![Reply {
        status: StatusCode::TOO_MANY_REQUESTS,
        body: json!({ "detail": "slow down" }),
        retry_after: Some(30),
    }])
    .await;

    let mut settings = base_settings();
    settings.integrations.wechat = provider(Some(&upstream.base_url), Some("wx-secret"));
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let (status, headers, body) = call(&app, Method::GET, "/api/v1/wechat/qrcode", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["detail"]["code"], "upstream_rate_limited");
    assert_eq!(
        headers
            .get(header::RETRY_AFTER)
            .expect("429 必须带 Retry-After")
            .to_str()
            .unwrap(),
        "30"
    );

    // 退避窗口内：不再打上游，仍回 429。
    let (status, _, _) = call(&app, Method::GET, "/api/v1/wechat/qrcode", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.hits().len(), 1, "冷却窗口内不重复打上游");
}

#[tokio::test]
async fn calendar_proxies_and_caches_within_ttl() {
    let upstream = spawn_upstream(vec![ok(json!({
        "data": [{ "symbol": "AAPL", "date": "2026-11-27", "epsEstimated": 1.5 }],
        "count": 1,
    }))])
    .await;

    let mut settings = base_settings();
    settings.integrations.calendar = provider(Some(&upstream.base_url), None);
    let store = Arc::new(MemoryIntegrationStore::new());
    let app = app(settings, store);

    let uri = "/api/v1/calendar/earnings?from=2026-11-27&to=2026-12-04";
    let (status, _, first) = call(&app, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["count"], 1);
    assert_eq!(first["data"][0]["symbol"], "AAPL");

    let (status, _, second) = call(&app, Method::GET, uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second, first);
    assert_eq!(upstream.hits().len(), 1, "TTL 内必须命中缓存");

    let (status, _, body) = call(
        &app,
        Method::GET,
        "/api/v1/calendar/earnings?from=2026-13-01",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_date_range");
}

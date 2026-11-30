//! 5 条 MCP OAuth 接口的契约测试（**离网**：token 端点是本机假上游，
//! 工具发现是注入的计数假实现）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::routing::post as axum_post;
use chrono::{SecondsFormat, Utc};
use roostbot_store::{McpTransport, PendingOAuthState, SnapshotToolDraft, UserMcpServerDraft};
use serde_json::{Value, json};

use super::*;
use crate::auth::Principal;
use crate::mcp_oauth::{
    McpDiscoveryError, McpToolDiscovery, OAuthProviderConfig, random_token, read_oauth, write_oauth,
};
use crate::secrets::V2SecretBox;

// ---------------------------------------------------------------- 测试脚手架

fn test_settings() -> roostbot_core::Settings {
    roostbot_core::Settings {
        env: roostbot_core::Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-mcp-oauth-tests"),
        market_base_url: None,
        integrations: roostbot_core::IntegrationSettings::default(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_disabled: false,
    }
}

#[derive(Debug, Default)]
struct FakeDiscovery {
    calls: AtomicUsize,
}

#[async_trait]
impl McpToolDiscovery for FakeDiscovery {
    async fn discover(
        &self,
        _server_url: &str,
        access_token: &str,
    ) -> Result<Vec<SnapshotToolDraft>, McpDiscoveryError> {
        assert_eq!(
            access_token, "at-plaintext",
            "发现必须带解封后的 access token"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            SnapshotToolDraft::new("read_file", "读文件", json!({"type": "object"})),
            SnapshotToolDraft::new("search", "搜索", json!({"type": "object"})),
            SnapshotToolDraft::new("fetch", "抓取", json!({"type": "object"})),
        ])
    }
}

fn state_with(discovery: Arc<dyn McpToolDiscovery>) -> AppState {
    AppState::builder(test_settings(), None)
        // 测试不依赖进程环境变量：默认就是"部署没配 OAuth"。
        .without_mcp_oauth()
        .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
        .with_mcp_discovery(discovery)
        .build()
}

fn default_state() -> AppState {
    state_with(Arc::new(FakeDiscovery::default()))
}

fn alice() -> Principal {
    Principal::new("alice")
}

async fn create_server(state: &AppState, user: &str, name: &str) {
    state
        .stores
        .mcp_user
        .create_server(
            user,
            UserMcpServerDraft {
                name: name.to_owned(),
                transport: McpTransport::Http,
                command: None,
                args: Vec::new(),
                env_refs: Vec::new(),
                url: Some("https://mcp.example.com/mcp".to_owned()),
                header_refs: Vec::new(),
                enabled: true,
                new_workspaces: true,
                description: String::new(),
                instruction: String::new(),
                tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
                placement: roostbot_store::McpPlacement::Host,
                discovery_uses_secrets: false,
            },
        )
        .await
        .expect("建用户级 server");
}

async fn store_oauth(state: &AppState, user: &str, name: &str, oauth: &OAuthProviderConfig) {
    let server = state
        .stores
        .mcp_user
        .get_server(user, name)
        .await
        .expect("server 存在");
    let provider_config = write_oauth(&server.provider_config, oauth);
    state
        .stores
        .mcp_user
        .set_provider_config(user, name, provider_config)
        .await
        .expect("写 provider_config");
}

fn seal(state: &AppState, plaintext: &str) -> String {
    String::from_utf8(state.secrets.seal(plaintext).expect("加密")).expect("UTF-8")
}

fn client_config(token_endpoint: &str) -> OAuthProviderConfig {
    OAuthProviderConfig {
        authorization_endpoint: Some("https://auth.example.com/authorize".to_owned()),
        token_endpoint: Some(token_endpoint.to_owned()),
        client_id: Some("client-abc".to_owned()),
        client_secret: None,
        scope: Some("mcp.read".to_owned()),
        redirect_uri: Some("https://app.example.com/api/v1/mcp/oauth/callback".to_owned()),
        access_token: None,
        refresh_token: None,
        token_type: None,
        expires_at: None,
        connected_at: None,
    }
}

fn connected_config(state: &AppState, token_endpoint: &str) -> OAuthProviderConfig {
    OAuthProviderConfig {
        access_token: Some(seal(state, "at-plaintext")),
        refresh_token: Some(seal(state, "rt-plaintext")),
        token_type: Some("Bearer".to_owned()),
        connected_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        expires_at: Some(
            (Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true),
        ),
        ..client_config(token_endpoint)
    }
}

/// 本机假 token 端点（离网）。
async fn spawn_token_endpoint(status: u16, body: Value) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑本机端口");
    let addr = listener.local_addr().expect("地址");
    let app = Router::new().route(
        "/token",
        axum_post(move || {
            let body = body.clone();
            async move {
                (
                    StatusCode::from_u16(status).expect("合法状态码"),
                    Json(body),
                )
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/token")
}

async fn add_pending(
    state: &AppState,
    oauth_state: &str,
    user: &str,
    server: &str,
    expires_in_seconds: i64,
) {
    let now = Utc::now();
    let offset = |seconds: i64| {
        (now + chrono::Duration::seconds(seconds)).to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    state
        .stores
        .mcp_user
        .create_pending_oauth(PendingOAuthState {
            state: oauth_state.to_owned(),
            user_id: user.to_owned(),
            server_name: server.to_owned(),
            redirect_uri: "https://app.example.com/api/v1/mcp/oauth/callback".to_owned(),
            return_to: None,
            code_verifier: "test-verifier".to_owned(),
            created_at: offset(0),
            expires_at: offset(expires_in_seconds),
        })
        .await
        .expect("落 pending state");
}

fn body(name: &str) -> StartPendingBody {
    StartPendingBody {
        name: Some(name.to_owned()),
        ..StartPendingBody::default()
    }
}

// ------------------------------------------------------------ start-pending

#[tokio::test]
async fn start_pending_requires_an_owned_server() {
    let state = default_state();
    let error = start_pending(State(state), alice(), Some(Json(body("missing"))))
        .await
        .expect_err("不存在的 server");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "mcp_server_not_found");
}

#[tokio::test]
async fn start_pending_without_client_config_is_400_not_configured() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    let error = start_pending(State(state), alice(), Some(Json(body("github"))))
        .await
        .expect_err("没有客户端配置");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_not_configured");
}

#[tokio::test]
async fn start_pending_persists_a_single_use_state_with_expiry() {
    let config = crate::mcp_surface::McpOAuthConfig::new(
        "https://auth.example.com/authorize",
        "deploy-client",
        "https://app.example.com/api/v1/mcp/oauth/callback",
        Some("mcp.read".to_owned()),
    )
    .with_token_url("https://auth.example.com/token");
    let state = AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .with_mcp_oauth_config(Arc::new(config))
        .with_secret_box(Arc::new(V2SecretBox::from_key([7_u8; 32])))
        .with_mcp_discovery(Arc::new(FakeDiscovery::default()))
        .build();
    create_server(&state, "alice", "github").await;

    let view = start_pending(State(state.clone()), alice(), Some(Json(body("github"))))
        .await
        .expect("部署配置齐全")
        .0;
    assert_eq!(view.expires_in, 600);
    assert_eq!(view.server, "github");
    assert!(
        view.authorize_url.contains("code_challenge_method=S256"),
        "必须带 PKCE: {}",
        view.authorize_url
    );
    assert!(view.authorize_url.contains(&view.state));
    assert!(
        !view.authorize_url.contains("client_secret"),
        "授权 URL 不能带 secret"
    );

    // state 落库：能认领一次，且过期时间在将来。
    let claimed = state
        .stores
        .mcp_user
        .claim_pending_oauth(&view.state)
        .await
        .expect("读 pending")
        .expect("state 应存在");
    assert!(claimed.expires_at > claimed.created_at);
    assert_eq!(claimed.user_id, "alice");
    assert_eq!(claimed.server_name, "github");
    assert_eq!(claimed.redirect_uri, view.redirect_uri);
    // 单次认领：立刻重放拿不到。
    assert!(
        state
            .stores
            .mcp_user
            .claim_pending_oauth(&view.state)
            .await
            .expect("读 pending")
            .is_none()
    );
}

#[tokio::test]
async fn start_pending_accepts_inline_client_config() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    let body = StartPendingBody {
        name: Some("github".to_owned()),
        authorization_endpoint: Some("https://auth.example.com/authorize".to_owned()),
        token_endpoint: Some("https://auth.example.com/token".to_owned()),
        client_id: Some("client-abc".to_owned()),
        client_secret: Some("inline-secret".to_owned()),
        redirect_uri: Some("https://app.example.com/cb".to_owned()),
        ..StartPendingBody::default()
    };
    let view = start_pending(State(state), alice(), Some(Json(body)))
        .await
        .expect("内联配置")
        .0;
    let encoded = serde_json::to_string(&view).expect("序列化");
    assert!(!encoded.contains("inline-secret"), "响应不能回显 secret");
    assert!(view.authorize_url.contains("client_id=client-abc"));
}

#[tokio::test]
async fn start_pending_other_users_server_is_404() {
    let state = default_state();
    create_server(&state, "bob", "github").await;
    let error = start_pending(State(state), alice(), Some(Json(body("github"))))
        .await
        .expect_err("别人的 server");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "mcp_server_not_found");
}

// ------------------------------------------------------- start-pending/upload

#[tokio::test]
async fn upload_stores_client_secret_encrypted_and_never_echoes_it() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    let token_endpoint = spawn_token_endpoint(200, json!({"access_token": "unused"})).await;
    let upload = UploadClientBody {
        name: Some("github".to_owned()),
        server: None,
        kind: None,
        authorization_endpoint: "https://auth.example.com/authorize".to_owned(),
        token_endpoint,
        client_id: "client-abc".to_owned(),
        client_secret: Some("super-secret-plaintext".to_owned()),
        scope: Some("mcp.read".to_owned()),
        redirect_uri: Some("https://app.example.com/cb".to_owned()),
        return_to: None,
    };
    let view = start_pending_upload(State(state.clone()), alice(), Json(upload))
        .await
        .expect("合法配置")
        .0;
    let encoded = serde_json::to_string(&view).expect("序列化");
    assert!(
        !encoded.contains("super-secret-plaintext"),
        "响应里不能出现 secret 明文: {encoded}"
    );

    let server = state
        .stores
        .mcp_user
        .get_server("alice", "github")
        .await
        .expect("server");
    let oauth = read_oauth(&server.provider_config).expect("oauth 段");
    let sealed = oauth.client_secret.clone().expect("secret 必须落库");
    assert_ne!(sealed, "super-secret-plaintext");
    assert!(sealed.starts_with("v1:"), "落库必须是 SecretBox 密文");
    assert_eq!(
        state.secrets.open(sealed.as_bytes()).expect("解封"),
        "super-secret-plaintext"
    );
    // Debug 也不能带明文。
    assert!(!format!("{oauth:?}").contains("super-secret-plaintext"));
}

#[tokio::test]
async fn upload_secret_never_reaches_the_log() {
    #[derive(Debug, Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("锁").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(capture.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let state = default_state();
    create_server(&state, "alice", "github").await;
    let token_endpoint = spawn_token_endpoint(200, json!({"access_token": "unused"})).await;
    let upload = UploadClientBody {
        name: Some("github".to_owned()),
        server: None,
        kind: None,
        authorization_endpoint: "https://auth.example.com/authorize".to_owned(),
        token_endpoint,
        client_id: "client-abc".to_owned(),
        client_secret: Some("log-secret-plaintext".to_owned()),
        scope: None,
        redirect_uri: Some("https://app.example.com/cb".to_owned()),
        return_to: None,
    };
    let _ = start_pending_upload(State(state), alice(), Json(upload))
        .await
        .expect("合法配置");
    drop(_guard);
    let log = String::from_utf8(capture.0.lock().expect("锁").clone()).expect("UTF-8");
    assert!(
        !log.contains("log-secret-plaintext"),
        "日志里不能出现 secret 明文: {log}"
    );
}

#[tokio::test]
async fn upload_route_answers_200_without_the_secret() {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let state = default_state();
    // 路由器里的 Principal 是 `user-<token>`（dev 占位鉴权），所以数据要建在
    // 请求头 `Bearer alice` 对应的主体下。
    create_server(&state, "user-alice", "github").await;
    let token_endpoint = spawn_token_endpoint(200, json!({"access_token": "unused"})).await;
    let app = crate::router::router(state);
    let payload = json!({
        "name": "github",
        "authorization_endpoint": "https://auth.example.com/authorize",
        "token_endpoint": token_endpoint,
        "client_id": "client-abc",
        "client_secret": "route-secret-plaintext",
        "redirect_uri": "https://app.example.com/cb",
    });
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/oauth/start-pending/upload")
                .header("authorization", "Bearer alice")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读体")
        .to_bytes();
    let text = String::from_utf8(bytes.to_vec()).expect("UTF-8");
    assert!(
        !text.contains("route-secret-plaintext"),
        "响应不能有 secret: {text}"
    );
    assert!(
        text.contains("authorize_url"),
        "响应必须是 started 形状: {text}"
    );
}

#[tokio::test]
async fn upload_rejects_a_non_http_authorization_endpoint() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    let upload = UploadClientBody {
        name: Some("github".to_owned()),
        server: None,
        kind: None,
        authorization_endpoint: "ftp://auth.example.com/authorize".to_owned(),
        token_endpoint: "https://auth.example.com/token".to_owned(),
        client_id: "client-abc".to_owned(),
        client_secret: None,
        scope: None,
        redirect_uri: None,
        return_to: None,
    };
    let error = start_pending_upload(State(state), alice(), Json(upload))
        .await
        .expect_err("非 http(s) 端点");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_client_invalid");
}

#[tokio::test]
async fn upload_other_users_server_is_404() {
    let state = default_state();
    create_server(&state, "bob", "github").await;
    let upload = UploadClientBody {
        name: Some("github".to_owned()),
        server: None,
        kind: None,
        authorization_endpoint: "https://auth.example.com/authorize".to_owned(),
        token_endpoint: "https://auth.example.com/token".to_owned(),
        client_id: "client-abc".to_owned(),
        client_secret: None,
        scope: None,
        redirect_uri: None,
        return_to: None,
    };
    let error = start_pending_upload(State(state), alice(), Json(upload))
        .await
        .expect_err("别人的 server");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ callback

#[tokio::test]
async fn callback_exchanges_code_and_never_returns_the_tokens() {
    let token_endpoint = spawn_token_endpoint(
        200,
        json!({
            "access_token": "at-plaintext",
            "refresh_token": "rt-plaintext",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "mcp.read",
        }),
    )
    .await;
    let state = default_state();
    create_server(&state, "alice", "github").await;
    store_oauth(&state, "alice", "github", &client_config(&token_endpoint)).await;
    add_pending(&state, "state-ok", "alice", "github", 600).await;

    let view = oauth_callback(
        State(state.clone()),
        Query(CallbackQuery {
            state: Some("state-ok".to_owned()),
            code: Some("auth-code".to_owned()),
            error: None,
            error_description: None,
        }),
    )
    .await
    .expect("换 token 成功")
    .0;
    assert_eq!(view["ok"], true);
    assert_eq!(view["server"], "github");
    assert_eq!(view["status"], "connected");
    let encoded = serde_json::to_string(&view).expect("序列化");
    assert!(!encoded.contains("at-plaintext"), "响应不能有 access token");
    assert!(
        !encoded.contains("rt-plaintext"),
        "响应不能有 refresh token"
    );

    let server = state
        .stores
        .mcp_user
        .get_server("alice", "github")
        .await
        .expect("server");
    let oauth = read_oauth(&server.provider_config).expect("oauth 段");
    let sealed_access = oauth.access_token.clone().expect("token 必须落库");
    assert_ne!(sealed_access, "at-plaintext");
    assert!(sealed_access.starts_with("v1:"));
    assert_eq!(
        state.secrets.open(sealed_access.as_bytes()).expect("解封"),
        "at-plaintext"
    );
    assert!(!format!("{oauth:?}").contains("at-plaintext"));
    assert!(oauth.expires_at.is_some());
    assert!(oauth.connected_at.is_some());
}

#[tokio::test]
async fn callback_rejects_an_unknown_state() {
    let state = default_state();
    let error = oauth_callback(
        State(state),
        Query(CallbackQuery {
            state: Some("never-issued".to_owned()),
            code: Some("code".to_owned()),
            error: None,
            error_description: None,
        }),
    )
    .await
    .expect_err("未知 state");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_state_invalid");
}

#[tokio::test]
async fn callback_rejects_an_expired_state() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    add_pending(&state, "state-old", "alice", "github", -5).await;
    let error = oauth_callback(
        State(state),
        Query(CallbackQuery {
            state: Some("state-old".to_owned()),
            code: Some("code".to_owned()),
            error: None,
            error_description: None,
        }),
    )
    .await
    .expect_err("过期 state");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_state_invalid");
}

#[tokio::test]
async fn callback_state_is_single_use() {
    let token_endpoint = spawn_token_endpoint(200, json!({"access_token": "at-plaintext"})).await;
    let state = default_state();
    create_server(&state, "alice", "github").await;
    store_oauth(&state, "alice", "github", &client_config(&token_endpoint)).await;
    add_pending(&state, "state-once", "alice", "github", 600).await;
    let query = || {
        Query(CallbackQuery {
            state: Some("state-once".to_owned()),
            code: Some("auth-code".to_owned()),
            error: None,
            error_description: None,
        })
    };
    let _ = oauth_callback(State(state.clone()), query())
        .await
        .expect("第一次成功");
    let error = oauth_callback(State(state), query())
        .await
        .expect_err("重放必须失败");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_state_invalid");
}

#[tokio::test]
async fn callback_exchange_failure_uses_a_stable_code_without_the_upstream_body() {
    // 上游错误体里故意放一个 token 形状的串：它不能出现在我们的错误里。
    let token_endpoint = spawn_token_endpoint(
        400,
        json!({"error": "invalid_grant", "access_token": "upstream-should-not-leak"}),
    )
    .await;
    let state = default_state();
    create_server(&state, "alice", "github").await;
    store_oauth(&state, "alice", "github", &client_config(&token_endpoint)).await;
    add_pending(&state, "state-bad", "alice", "github", 600).await;

    let error = oauth_callback(
        State(state),
        Query(CallbackQuery {
            state: Some("state-bad".to_owned()),
            code: Some("auth-code".to_owned()),
            error: None,
            error_description: None,
        }),
    )
    .await
    .expect_err("上游 400");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.detail_json()["code"], "oauth_exchange_failed");
    assert!(
        !error
            .detail_json()
            .to_string()
            .contains("upstream-should-not-leak"),
        "错误体不能转述上游响应"
    );
}

// ----------------------------------------------------------- refresh-schemas

#[tokio::test]
async fn refresh_schemas_rediscovers_tools_and_rewrites_the_snapshot() {
    let discovery = Arc::new(FakeDiscovery::default());
    let state = state_with(discovery.clone());
    create_server(&state, "alice", "github").await;
    store_oauth(
        &state,
        "alice",
        "github",
        &connected_config(&state, "https://auth.example.com/token"),
    )
    .await;

    let view = refresh_schemas(State(state.clone()), alice(), AxumPath("github".to_owned()))
        .await
        .expect("刷新成功")
        .0;
    assert_eq!(view["tool_count"], 3);
    assert_eq!(view["server_name"], "github");
    assert_eq!(view["status"], "ok");
    assert!(view["discovered_at"].as_str().is_some());
    assert_eq!(
        discovery.calls.load(Ordering::SeqCst),
        1,
        "必须真的发现一次"
    );

    let snapshot = state
        .stores
        .mcp_snapshots
        .snapshot(&roostbot_store::McpServerKey::user("alice", "github"))
        .await
        .expect("读快照");
    assert_eq!(snapshot.tools.len(), 3);
}

#[tokio::test]
async fn refresh_schemas_without_a_connection_is_404() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    let error = refresh_schemas(State(state), alice(), AxumPath("github".to_owned()))
        .await
        .expect_err("没有连接");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "oauth_not_configured");
}

#[tokio::test]
async fn refresh_schemas_other_users_server_is_404() {
    let state = default_state();
    create_server(&state, "bob", "github").await;
    let error = refresh_schemas(State(state), alice(), AxumPath("github".to_owned()))
        .await
        .expect_err("别人的 server");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "mcp_server_not_found");
}

// ------------------------------------------------------------------ disconnect

#[tokio::test]
async fn disconnect_clears_tokens_and_keeps_the_client_config() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    store_oauth(
        &state,
        "alice",
        "github",
        &connected_config(&state, "https://auth.example.com/token"),
    )
    .await;

    let view = disconnect(State(state.clone()), alice(), AxumPath("github".to_owned()))
        .await
        .expect("解绑")
        .0;
    assert_eq!(view["ok"], true);

    let server = state
        .stores
        .mcp_user
        .get_server("alice", "github")
        .await
        .expect("server 本身必须还在");
    let oauth = read_oauth(&server.provider_config).expect("客户端配置保留");
    assert!(!oauth.is_connected(), "token 引用必须清掉");
    assert!(oauth.access_token.is_none());
    assert!(oauth.refresh_token.is_none());
    assert!(oauth.expires_at.is_none());
    assert_eq!(oauth.client_id.as_deref(), Some("client-abc"));
    assert!(oauth.authorization_endpoint.is_some());
}

#[tokio::test]
async fn disconnect_then_refresh_reports_not_configured() {
    let state = default_state();
    create_server(&state, "alice", "github").await;
    store_oauth(
        &state,
        "alice",
        "github",
        &connected_config(&state, "https://auth.example.com/token"),
    )
    .await;
    let _ = disconnect(State(state.clone()), alice(), AxumPath("github".to_owned()))
        .await
        .expect("解绑");
    let error = refresh_schemas(State(state), alice(), AxumPath("github".to_owned()))
        .await
        .expect_err("解绑后不能刷新");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "oauth_not_configured");
}

#[tokio::test]
async fn disconnect_other_users_server_is_404() {
    let state = default_state();
    create_server(&state, "bob", "github").await;
    let error = disconnect(State(state), alice(), AxumPath("github".to_owned()))
        .await
        .expect_err("别人的 server");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.detail_json()["code"], "mcp_server_not_found");
}

// ------------------------------------------------------------------ 401

#[tokio::test]
async fn the_authenticated_routes_reject_a_request_without_a_bearer() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let app = crate::router::router(default_state());
    let requests = [
        Request::builder()
            .method("POST")
            .uri("/api/v1/mcp/oauth/start-pending")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap(),
        Request::builder()
            .method("POST")
            .uri("/api/v1/mcp/oauth/start-pending/upload")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap(),
        Request::builder()
            .method("POST")
            .uri("/api/v1/mcp/servers/github/oauth/refresh-schemas")
            .body(Body::empty())
            .unwrap(),
        Request::builder()
            .method("DELETE")
            .uri("/api/v1/mcp/servers/github/oauth")
            .body(Body::empty())
            .unwrap(),
    ];
    for request in requests {
        let response = app.clone().oneshot(request).await.expect("请求");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "没有 Bearer 必须 401"
        );
    }
    // callback 是授权服务器的跨站回跳，**不能**要求 Bearer；没有 state 时是 400。
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/mcp/oauth/callback")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("请求");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn state_token_shape_is_opaque_and_unique() {
    let first = random_token();
    let second = random_token();
    assert!(first.len() >= 43, "32 字节 base64url 至少 43 字符");
    assert_ne!(first, second);
    assert!(!first.contains('='), "URL-safe 无补位");
}

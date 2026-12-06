//! 网关内部 API 的契约测试：签发、校验、过期、vault 最小签发、鉴权、无 reveal。
//!
//! 全部离网：内存存储 + 回环服务（`tower::ServiceExt::oneshot`），不绑端口。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_core::WorkspaceId;
use roostbot_gateway::routes::router;
use roostbot_gateway::state::{GatewayConfig, GatewayState};
use roostbot_grant::{
    EgressClaim, GrantRequest, GrantResponse, GrantSigner, GrantSubject, IntrospectRequest,
    IntrospectResponse, VaultStatus,
};
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
use roostbot_store::{
    ApprovalMode, BotStatus, BotStore, McpServerDraft, McpStore, McpTransport, MemoryBotStore,
    MemoryMcpStore, MemoryUserMcpStore, MemoryWorkspaceStore, NewBot, WorkspaceStore,
};
use roostbot_vault::{SecretBox, V2SecretBox};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const SERVICE_TOKEN: &str = "svc-test-token";
const USER: &str = "user-a";

struct Fixture {
    state: GatewayState,
    workspace_id: WorkspaceId,
    bot_id: Uuid,
}

async fn fixture() -> Fixture {
    let mcp = Arc::new(MemoryMcpStore::new());
    let mcp_user = Arc::new(MemoryUserMcpStore::new());
    let bots = Arc::new(MemoryBotStore::new());
    let workspaces = Arc::new(MemoryWorkspaceStore::new());
    let secrets: Arc<dyn SecretBox> = Arc::new(V2SecretBox::from_key([9_u8; 32]));

    let workspace_id = WorkspaceId::now();
    workspaces
        .create(Workspace {
            id: workspace_id,
            owner_id: USER.to_owned(),
            name: "home".to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            status: WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: workspace_id.to_string(),
            root_path: format!("/data/workspaces/{workspace_id}"),
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .expect("建工作区");

    // 两个密钥，只有 A 被 server 引用。
    for name in ["A", "B"] {
        mcp.create_user_secret(
            USER,
            name,
            secrets.seal(&format!("{name}-value")).expect("封装"),
            format!("fp-{name}"),
            "",
        )
        .await
        .expect("写 vault secret");
    }
    mcp.create_server(
        workspace_id,
        McpServerDraft {
            name: "s1".to_owned(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_owned()),
            args: Vec::new(),
            env_refs: vec!["A".to_owned()],
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            placement: roostbot_store::McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            source_plugin: None,
        },
    )
    .await
    .expect("建 server");

    let bot_id = Uuid::now_v7();
    bots.create_bot(NewBot {
        id: bot_id,
        user_id: USER.to_owned(),
        workspace_id: Some(workspace_id.as_uuid()),
        name: "analyst".to_owned(),
        role: "analyst".to_owned(),
        runtime: "rust".to_owned(),
        persona: String::new(),
        avatar: json!({}),
        provider: None,
        model: None,
        skills: Vec::new(),
        tools_allow: vec!["read_file".to_owned()],
        tools_deny: vec!["publish_artifact".to_owned()],
        approval: ApprovalMode::Ask,
        memory_scopes: Vec::new(),
        status: BotStatus::Active,
        primary_thread_id: None,
        created_by: USER.to_owned(),
    })
    .await
    .expect("建 bot");

    let state = GatewayState {
        mcp,
        mcp_user,
        bots,
        workspaces,
        secrets,
        signer: GrantSigner::from_key([7_u8; 32]),
        config: Arc::new(GatewayConfig {
            ttl_secs: 300,
            service_token: SERVICE_TOKEN.to_owned(),
            guarded_tools: vec!["publish_artifact".to_owned()],
            egress: EgressClaim::default(),
        }),
        // 契约测试不需要 collector：disabled 句柄让 RED 中间件彻底 no-op。
        telemetry: roostbot_telemetry_otlp::Telemetry::disabled(),
    };
    Fixture {
        state,
        workspace_id,
        bot_id,
    }
}

impl Fixture {
    async fn post(&self, uri: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router(self.state.clone())
            .oneshot(builder.body(Body::from(body.to_string())).expect("请求"))
            .await
            .expect("路由不 panic");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应")
            .to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    fn run_request(&self) -> GrantRequest {
        GrantRequest {
            user_id: USER.to_owned(),
            workspace_id: Some(self.workspace_id.to_string()),
            run_id: Some(Uuid::now_v7().to_string()),
            computer_id: None,
            bot_id: Some(self.bot_id.to_string()),
        }
    }
}

/// 1) 签发 → introspect 拿到同一份声明；权限 / 沙箱 / 指纹都在里面。
#[tokio::test]
async fn issue_then_introspect_round_trip() {
    let fixture = fixture().await;
    let (status, body) = fixture
        .post(
            "/internal/v1/grants",
            Some(SERVICE_TOKEN),
            serde_json::to_value(fixture.run_request()).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issued: GrantResponse = serde_json::from_value(body).expect("grant 响应");

    assert_eq!(issued.claims.user_id, USER);
    assert_eq!(issued.claims.exp - issued.claims.iat, 300);
    assert!(matches!(issued.claims.subject, GrantSubject::Run { .. }));
    assert_eq!(issued.claims.tools.allow, vec!["read_file"]);
    assert_eq!(issued.claims.tools.deny, vec!["publish_artifact"]);
    assert_eq!(issued.claims.tools.guarded, vec!["publish_artifact"]);
    assert_eq!(issued.claims.tools.approval, "ask");
    assert_eq!(issued.claims.sandbox.workspace_access, "workspace_write");
    assert_eq!(issued.claims.sandbox.writable_roots.len(), 1);
    let identity = issued.claims.identity.clone().expect("bot 身份");
    assert_eq!(identity.bot_id, fixture.bot_id.to_string());

    let (status, body) = fixture
        .post(
            "/internal/v1/grants/introspect",
            Some(SERVICE_TOKEN),
            serde_json::to_value(IntrospectRequest {
                token: issued.token.clone(),
            })
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let verified: IntrospectResponse = serde_json::from_value(body).expect("introspect 响应");
    assert!(verified.active);
    assert_eq!(verified.claims.expect("claims"), issued.claims);
}

/// 2) 只签发**被引用**的 secret（A），不把用户的 B 带出来。
#[tokio::test]
async fn only_referenced_secrets_are_issued() {
    let fixture = fixture().await;
    let (status, body) = fixture
        .post(
            "/internal/v1/grants",
            Some(SERVICE_TOKEN),
            serde_json::to_value(fixture.run_request()).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let issued: GrantResponse = serde_json::from_value(body).expect("grant 响应");
    assert_eq!(issued.vault.status, VaultStatus::Ready);
    assert_eq!(issued.vault.secrets.keys().collect::<Vec<_>>(), vec!["A"]);
    assert_eq!(issued.vault.secrets["A"], "A-value");
    assert!(!issued.vault.secrets.contains_key("B"), "B 没被引用");
    assert_eq!(issued.claims.vault.refs, vec!["A"]);
    assert!(issued.claims.vault.fingerprint.is_some());
    // 令牌里没有明文。
    assert!(!issued.token.contains("A-value"));
}

/// 3) 过期的 grant 被拒（active=false, reason=expired）。
#[tokio::test]
async fn expired_grant_is_rejected() {
    let fixture = fixture().await;
    let issued = roostbot_gateway::grants::issue(&fixture.state, fixture.run_request())
        .await
        .expect("签发");
    let mut claims = issued.claims;
    claims.iat -= 3_600;
    claims.exp = claims.iat + 60;
    let token = fixture.state.signer.issue(&claims).expect("重签");

    let (status, body) = fixture
        .post(
            "/internal/v1/grants/introspect",
            Some(SERVICE_TOKEN),
            serde_json::to_value(IntrospectRequest { token }).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let verified: IntrospectResponse = serde_json::from_value(body).expect("introspect 响应");
    assert!(!verified.active);
    assert_eq!(verified.reason.as_deref(), Some("expired"));
}

/// 4) 篡改令牌 → 拒绝。改签名尾字节是 "签名不匹配"；结构坏了才是 "格式错误"。
#[tokio::test]
async fn tampered_grant_is_rejected() {
    let fixture = fixture().await;
    let issued = roostbot_gateway::grants::issue(&fixture.state, fixture.run_request())
        .await
        .expect("签发");
    let mut token = issued.token.clone();
    token.push('x');
    let (status, body) = fixture
        .post(
            "/internal/v1/grants/introspect",
            Some(SERVICE_TOKEN),
            serde_json::to_value(IntrospectRequest {
                token: token.clone(),
            })
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let verified: IntrospectResponse = serde_json::from_value(body).expect("introspect 响应");
    assert!(!verified.active);
    assert_eq!(verified.reason.as_deref(), Some("bad_signature"));

    // 把载荷换掉但保留原签名：同样不能通过。
    let (_, signature) = token.split_once('.').expect("分隔符");
    let forged = format!("eyJ1c2VyX2lkIjoidXNlci1iIn0.{signature}");
    let (status, body) = fixture
        .post(
            "/internal/v1/grants/introspect",
            Some(SERVICE_TOKEN),
            serde_json::to_value(IntrospectRequest { token: forged }).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let verified: IntrospectResponse = serde_json::from_value(body).expect("introspect 响应");
    assert!(!verified.active);
    assert_eq!(verified.reason.as_deref(), Some("bad_signature"));

    // 连分隔符都没有 → 格式错误。
    let (status, body) = fixture
        .post(
            "/internal/v1/grants/introspect",
            Some(SERVICE_TOKEN),
            serde_json::to_value(IntrospectRequest {
                token: "no-dot".to_owned(),
            })
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let verified: IntrospectResponse = serde_json::from_value(body).expect("introspect 响应");
    assert!(!verified.active);
    assert_eq!(verified.reason.as_deref(), Some("malformed"));
}

/// 5) 内部路由要服务令牌；错令牌 / 没令牌都是 401。
#[tokio::test]
async fn internal_routes_require_service_token() {
    let fixture = fixture().await;
    let body = serde_json::to_value(fixture.run_request()).unwrap();
    let (status, _) = fixture
        .post("/internal/v1/grants", None, body.clone())
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = fixture
        .post("/internal/v1/grants", Some("wrong"), body)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// 6) 没有 reveal / 反代路由：只有 health + 两条 grant 路由。
#[tokio::test]
async fn no_reveal_or_reverse_proxy_routes() {
    let fixture = fixture().await;
    for uri in [
        "/internal/v1/grants/reveal",
        "/internal/v1/vault/secrets",
        "/v1/chat/completions",
    ] {
        let response = router(fixture.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {SERVICE_TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .expect("路由不 panic");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    let response = router(fixture.state)
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("路由不 panic");
    assert_eq!(response.status(), StatusCode::OK);
}

/// 7) 请求必须恰好一个 subject；工作区必须属于该用户。
#[tokio::test]
async fn invalid_requests_are_rejected() {
    let fixture = fixture().await;
    let mut request = fixture.run_request();
    request.computer_id = Some(Uuid::now_v7().to_string());
    let (status, body) = fixture
        .post(
            "/internal/v1/grants",
            Some(SERVICE_TOKEN),
            serde_json::to_value(request).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "invalid_subject");

    let mut request = fixture.run_request();
    request.user_id = "user-b".to_owned();
    let (status, body) = fixture
        .post(
            "/internal/v1/grants",
            Some(SERVICE_TOKEN),
            serde_json::to_value(request).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "workspace_not_found");
}

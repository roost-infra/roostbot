//! 网关接线契约测试（ADR 0023 / issue #126）。
//!
//! 断言的是**调用关系**，不是网关内部实现（那在 `apps/gateway/tests/grants.rs`）：
//!
//! 1. `start_turn` 成功路径**只调一次**网关，且拿到 vault 后写 0600 文件；
//! 2. 只写网关签发的名字（没被引用的 secret 不落盘）；
//! 3. 网关不可用时回合 503 `gateway_unavailable`，**不落地任何明文密钥**；
//! 4. 回合没起跑（`PendingVault` 未 `commit`）时明文文件被删掉。
//!
//! 全部离网：假 `GrantIssuer` + 内存存储 + 临时 `data_dir` + echo 模型。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_api::EchoModel;
use roostbot_api::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_api::gateway::{GrantClientError, GrantIssuer};
use roostbot_core::{Env, RunId, Settings, WorkspaceId};
use roostbot_grant::{
    EgressClaim, GRANT_ISSUER, GrantClaims, GrantRequest, GrantResponse, SandboxClaim,
    ToolPermissions, VaultClaim, VaultIssue, VaultStatus,
};
use roostbot_policy::SandboxPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "gateway-token";
const USER_ID: &str = "user-gateway-toke";

fn user_id() -> String {
    // 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
    let raw = format!("user-{}", &TOKEN[..TOKEN.len().min(12)]);
    assert_eq!(raw, USER_ID);
    raw
}

/// 网关的替身：记调用次数；`fail` 时像网络不可达一样报错。
#[derive(Debug)]
struct FakeIssuer {
    calls: AtomicUsize,
    fail: bool,
    /// 网关认为本回合被引用的明文（api 只该把这份写出去）。
    secrets: BTreeMap<String, String>,
}

impl FakeIssuer {
    fn ok(secrets: BTreeMap<String, String>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail: false,
            secrets,
        })
    }

    fn down() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail: true,
            secrets: BTreeMap::new(),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl GrantIssuer for FakeIssuer {
    async fn issue(&self, request: GrantRequest) -> Result<GrantResponse, GrantClientError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(GrantClientError::Transport("connection refused".to_owned()));
        }
        let subject = request.subject().expect("测试请求带 run_id");
        let now = chrono::Utc::now().timestamp();
        let claims = GrantClaims {
            iss: GRANT_ISSUER.to_owned(),
            iat: now,
            exp: now + 300,
            jti: uuid::Uuid::now_v7().to_string(),
            user_id: request.user_id,
            workspace_id: request.workspace_id,
            subject: subject.clone(),
            identity: None,
            tools: ToolPermissions {
                approval: "ask".to_owned(),
                ..ToolPermissions::default()
            },
            sandbox: SandboxClaim {
                workspace_access: "workspace_write".to_owned(),
                policy_ref: "workspace:workspace_write".to_owned(),
                policy: SandboxPolicy::WorkspaceWrite {
                    writable_roots: Vec::new(),
                    network_access: false,
                    excluded: Vec::new(),
                },
                writable_roots: Vec::new(),
            },
            egress: EgressClaim::default(),
            vault: VaultClaim {
                status: VaultStatus::Ready,
                fingerprint: Some("fp-test".to_owned()),
                refs: self.secrets.keys().cloned().collect(),
                missing: Vec::new(),
            },
        };
        Ok(GrantResponse {
            token: "fake-grant-token".to_owned(),
            claims,
            vault: VaultIssue {
                status: VaultStatus::Ready,
                fingerprint: Some("fp-test".to_owned()),
                refs: self.secrets.keys().cloned().collect(),
                missing: Vec::new(),
                secrets: self.secrets.clone(),
            },
        })
    }
}

struct Harness {
    app: Router,
    state: AppState,
    data_dir: tempfile::TempDir,
}

impl Harness {
    fn with_issuer(issuer: Arc<FakeIssuer>) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let state = AppState::builder(settings, None)
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .with_grant_issuer(issuer)
            .build();
        Self {
            app: roostbot_api::router(state.clone()),
            state,
            data_dir,
        }
    }

    async fn send(&self, method: Method, uri: &str, body: Option<Value>) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        let body = if let Some(body) = body {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        self.app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
            .await
            .expect("路由不应 panic")
    }

    async fn create_workspace(&self) -> WorkspaceId {
        // `home` 是保留名（会懒创建），测试用普通名字。
        let response = self
            .send(
                Method::POST,
                "/api/v1/workspaces",
                Some(json!({ "name": "gw-workspace" })),
            )
            .await;
        let status = response.status();
        let body = json_body(response).await;
        assert_eq!(status, StatusCode::CREATED, "建工作区应 201: {body}");
        body["workspace_id"]
            .as_str()
            .or_else(|| body["id"].as_str())
            .expect("workspace id")
            .parse()
            .expect("workspace id 是 UUID")
    }

    async fn start_turn(&self) -> (StatusCode, Value) {
        let workspace_id = self.create_workspace().await;
        let response = self
            .send(
                Method::POST,
                "/api/v1/threads",
                Some(json!({
                    "workspace_id": workspace_id.to_string(),
                    "title": "网关接线",
                })),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "建线程应 201");
        let thread = json_body(response).await;
        let thread_id = thread["thread_id"].as_str().expect("thread_id");

        let response = self
            .send(
                Method::POST,
                &format!("/api/v1/threads/{thread_id}/messages"),
                Some(json!({ "message": "你好" })),
            )
            .await;
        let status = response.status();
        (status, json_body(response).await)
    }

    /// `data_dir` 下所有 `mcp_vault_secrets.json`（递归；正常路径应该一个都没有）。
    fn vault_files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.file_name().and_then(|name| name.to_str())
                    == Some("mcp_vault_secrets.json")
                {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(self.data_dir.path(), &mut found);
        found
    }
}

async fn json_body(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes();
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("响应体是 JSON")
    }
}

fn referenced() -> BTreeMap<String, String> {
    BTreeMap::from([("GH_TOKEN".to_owned(), "gh-secret-value".to_owned())])
}

/// 1) 起回合成功路径：网关只被打一次，拿到 grant 才起跑。
#[tokio::test]
async fn start_turn_calls_gateway_exactly_once() {
    let issuer = FakeIssuer::ok(referenced());
    let harness = Harness::with_issuer(issuer.clone());

    let (status, body) = harness.start_turn().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        issuer.calls(),
        1,
        "起回合只调一次网关；工具调用/模型流不再回网关"
    );
}

/// 2) 网关挂了：回合不接受（503 `gateway_unavailable`），且**不落地明文**。
#[tokio::test]
async fn gateway_down_fails_the_turn_without_writing_plaintext() {
    let issuer = FakeIssuer::down();
    let harness = Harness::with_issuer(issuer.clone());

    let (status, body) = harness.start_turn().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    // 错误形状是 FastAPI 兼容的 `{"detail": {...}}`（前端按这个解析）。
    assert_eq!(body["detail"]["code"], "gateway_unavailable", "{body}");
    assert_eq!(issuer.calls(), 1, "失败路径也只该试一次");
    assert!(
        harness.vault_files().is_empty(),
        "网关不可用时不能有任何明文密钥落盘：{:?}",
        harness.vault_files()
    );
}

/// 3) 签发结果 → 0600 文件，只含网关签发的名字；未 `commit` 则被删掉。
#[tokio::test]
async fn vault_file_is_0600_and_removed_unless_committed() {
    let issuer = FakeIssuer::ok(referenced());
    let harness = Harness::with_issuer(issuer.clone());
    let workspace_id = harness.create_workspace().await;
    let run_id = RunId::now();

    let prepared = roostbot_api::vault::prepare_vault_for_run(
        &harness.state,
        &user_id(),
        workspace_id,
        run_id,
        None,
    )
    .await
    .expect("网关可用时签发");
    let root = harness.state.workspace_root_for_id(workspace_id).await;
    let expected =
        roostbot_api::vault::run_dir(&root, run_id).join(roostbot_api::vault::VAULT_FILE_NAME);
    assert!(expected.exists(), "起跑前文件应已写好：{expected:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&expected)
            .expect("读 metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "vault 文件必须是 0600（实际 {mode:o}）");
    }
    let written: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(&expected).expect("读文件")).expect("JSON");
    assert_eq!(
        written.keys().collect::<Vec<_>>(),
        vec!["GH_TOKEN"],
        "只写网关签发的名字"
    );

    // 没起跑就丢弃 → 明文文件必须消失。
    drop(prepared.vault);
    assert!(!expected.exists(), "未提交的 vault 文件必须被删掉");
}

/// 4) 起跑路径提交后，文件交给 run 生命周期（这里只验证 `commit` 不删）。
#[tokio::test]
async fn committed_vault_file_survives_until_run_cleanup() {
    let issuer = FakeIssuer::ok(referenced());
    let harness = Harness::with_issuer(issuer);
    let workspace_id = harness.create_workspace().await;
    let run_id = RunId::now();

    let prepared = roostbot_api::vault::prepare_vault_for_run(
        &harness.state,
        &user_id(),
        workspace_id,
        run_id,
        None,
    )
    .await
    .expect("签发");
    let path = prepared.vault.commit().expect("有引用就应有文件");
    assert!(path.exists(), "commit 之后文件留给 run 收尾删除");
    roostbot_api::vault::remove_vault_file(&path);
    assert!(!path.exists());
}

/// 5) token + claims 跟着回合走，**明文不跟**（明文只留在 run 目录的文件里）。
#[tokio::test]
async fn grant_snapshot_leaves_the_vault_layer_without_plaintext() {
    let issuer = FakeIssuer::ok(referenced());
    let harness = Harness::with_issuer(issuer);
    let workspace_id = harness.create_workspace().await;
    let run_id = RunId::now();

    let prepared = roostbot_api::vault::prepare_vault_for_run(
        &harness.state,
        &user_id(),
        workspace_id,
        run_id,
        None,
    )
    .await
    .expect("网关可用时签发");
    let grant = prepared.grant.expect("配置了网关就必须带 grant");
    assert_eq!(grant.token, "fake-grant-token", "token 要跟着回合走");
    assert_eq!(
        grant.claims.vault.refs,
        vec!["GH_TOKEN".to_owned()],
        "claims 里只有被引用的名字"
    );
    // `RunStart` / 日志都可能 `{:?}` 这个值：明文一个字节都不能出现。
    let debug = format!("{grant:?}");
    assert!(
        !debug.contains("gh-secret-value"),
        "grant 不能携带 vault 明文：{debug}"
    );

    drop(prepared.vault);
}

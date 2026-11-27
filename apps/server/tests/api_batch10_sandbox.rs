//! 批次 10 契约测试：6 条沙箱接口（`docs/batches/batch-10-container-exec.md` §3）。
//!
//! 全部**离网、离 docker**：`AppState::builder(...).with_sandbox(假 provider)` 注入
//! 一个只记录调用的 `SandboxProvider`，所以断言的是"接线形状"（状态码、响应体、
//! provider 收到什么 argv），不是容器真的起来了 —— 后者是
//! `roostbot-sandbox::docker` 里 `#[ignore]` 的集成测试。
//!
//! 每个用例都断言状态码 + 响应体（AGENTS.md 第 6 条）；错误体必须是
//! `{"detail": {"code": ...}}`，与既有契约一致。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, PreviewProvider, PreviewUrl,
    SandboxFailureKind, SandboxHandle, SandboxProvider, SandboxProviderKind, SandboxSpec,
    SandboxState,
};
use roostbot_policy::SandboxPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";

/// 假的沙箱：记录 create/stop 次数与所有 exec 的 argv，状态由测试驱动。
#[derive(Debug, Default)]
struct FakeSandbox {
    creates: AtomicUsize,
    stops: AtomicUsize,
    state: Mutex<Option<SandboxState>>,
    requests: Arc<Mutex<Vec<ExecRequest>>>,
    /// 是否支持预览（`false` = 501 路径）。
    preview: bool,
}

impl FakeSandbox {
    fn with_preview() -> Self {
        Self {
            preview: true,
            ..Self::default()
        }
    }

    fn requests(&self) -> Vec<ExecRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn state(&self) -> SandboxState {
        self.state.lock().unwrap().unwrap_or(SandboxState::Gone)
    }

    fn set_state(&self, state: SandboxState) {
        *self.state.lock().unwrap() = Some(state);
    }
}

#[async_trait]
impl SandboxProvider for FakeSandbox {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Docker
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(
            format!("fake-ws-{}", &workspace_id[..8]),
            SandboxProviderKind::Docker,
        )
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        self.creates.fetch_add(1, Ordering::SeqCst);
        self.set_state(SandboxState::Ready);
        Ok(self.handle_for(&spec.workspace_id))
    }

    async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        Ok(self.state())
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.set_state(SandboxState::Stopped);
        Ok(())
    }

    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "fake provider 没有 archive".to_owned(),
        })
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        self.set_state(SandboxState::Gone);
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "fake provider 没有 idle 停机".to_owned(),
        })
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(json!({ "provider": "fake" }))
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        roostbot_exec::classify_exec_error(err)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::new(FakeExec {
            requests: Arc::clone(&self.requests),
        }))
    }

    fn preview(&self) -> Option<Arc<dyn PreviewProvider>> {
        self.preview.then(|| {
            Arc::new(FakePreview {
                support: Arc::new(AtomicUsize::new(1)),
            }) as Arc<dyn PreviewProvider>
        })
    }
}

/// 记录 argv 并回放成功。
#[derive(Debug)]
struct FakeExec {
    requests: Arc<Mutex<Vec<ExecRequest>>>,
}

#[async_trait]
impl ExecServer for FakeExec {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        self.requests.lock().unwrap().push(request);
        Ok(ExecResult {
            exit_code: 0,
            stdout: "ok\n".to_owned(),
            stderr: String::new(),
            duration_ms: 3,
            denial: None,
        })
    }

    async fn read_file(&self, _path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Err(ExecError::Unavailable("n/a".to_owned()))
    }

    async fn write_file(
        &self,
        _path: &str,
        _contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        Err(ExecError::Unavailable("n/a".to_owned()))
    }

    async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
        Err(ExecError::Unavailable("n/a".to_owned()))
    }
}

/// 支持预览的假能力：`support = 0` 时返回 `Ok(None)`（端口没映射）。
#[derive(Debug)]
struct FakePreview {
    support: Arc<AtomicUsize>,
}

#[async_trait]
impl PreviewProvider for FakePreview {
    async fn preview_url(
        &self,
        _handle: &SandboxHandle,
        port: u16,
    ) -> Result<Option<PreviewUrl>, ExecError> {
        if self.support.load(Ordering::SeqCst) == 0 {
            return Ok(None);
        }
        Ok(Some(PreviewUrl {
            url: format!("http://127.0.0.1:{port}"),
            expires_at: None,
        }))
    }
}

struct Harness {
    app: axum::Router,
    sandbox: Arc<FakeSandbox>,
    _data_dir: tempfile::TempDir,
}

impl Harness {
    fn new(configured: bool) -> Self {
        Self::with_sandbox(configured.then(|| Arc::new(FakeSandbox::default())))
    }

    fn with_preview() -> Self {
        Self::with_sandbox(Some(Arc::new(FakeSandbox::with_preview())))
    }

    fn with_sandbox(sandbox: Option<Arc<FakeSandbox>>) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        let mut builder = AppState::builder(settings, None);
        builder = match &sandbox {
            Some(sandbox) => builder.with_sandbox(Arc::clone(sandbox) as Arc<dyn SandboxProvider>),
            None => builder.without_sandbox(),
        };
        Self {
            app: router(builder.build()),
            sandbox: sandbox.unwrap_or_default(),
            _data_dir: data_dir,
        }
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let raw = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, ALICE);
        if raw.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(raw.map_or_else(Body::empty, Body::from))
                    .unwrap(),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}; {}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, body)
    }

    async fn workspace(&self) -> String {
        let (status, body) = self
            .send(
                "POST",
                "/api/v1/workspaces",
                Some(json!({ "name": "sandbox" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        // P2.2：带执行面的部署创建第一个工作区时会自动建一台电脑，那也是一次
        // `provider.create`。本文件断言的是**沙箱接口**的调用次数，所以从这里
        // 重新计数。
        self.sandbox.creates.store(0, Ordering::SeqCst);
        self.sandbox.stops.store(0, Ordering::SeqCst);
        body["id"].as_str().unwrap().to_owned()
    }
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

/// 9a：`start` 幂等 —— 重复调用成功、复用同一台机器、状态 ready。
#[tokio::test]
async fn start_is_idempotent() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;
    let uri = format!("/api/v1/workspaces/{workspace}/start");

    let (status, first) = harness.send("POST", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["state"], "ready");
    assert_eq!(first["provider"], "docker");
    let handle = first["handle_id"]
        .as_str()
        .expect("必须回 handle_id")
        .to_owned();

    let (status, second) = harness.send("POST", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "重复 start 不能 409/500: {second}");
    assert_eq!(second["handle_id"], handle, "同一工作区复用同一台机器");
    assert_eq!(second["state"], "ready");
    assert_eq!(
        harness.sandbox.creates.load(Ordering::SeqCst),
        2,
        "provider 的 create 幂等由它自己保证，控制面每次都调"
    );
}

/// 9b：`stop` 幂等 —— 停机后状态 stopped，重复调用仍然成功。
#[tokio::test]
async fn stop_is_idempotent() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;
    let uri = format!("/api/v1/workspaces/{workspace}/stop");

    for attempt in 0..2 {
        let (status, body) = harness.send("POST", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "第 {attempt} 次 stop: {body}");
        assert_eq!(body["state"], "stopped");
        assert_eq!(body["provider"], "docker");
    }
    assert_eq!(harness.sandbox.stops.load(Ordering::SeqCst), 2);
    assert_eq!(
        harness.sandbox.creates.load(Ordering::SeqCst),
        0,
        "stop 不能先把机器起来（create=0）"
    );
}

/// `sandbox/stats` 的形状：`{ state, provider, uptime_ms }`。
#[tokio::test]
async fn stats_reports_state_provider_and_uptime() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;
    harness.sandbox.set_state(SandboxState::Ready);

    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace}/sandbox/stats"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "ready");
    assert_eq!(body["provider"], "docker");
    // 假 provider 的 metadata 没有 created_at：只能报 0，不能猜。
    assert_eq!(body["uptime_ms"], 0);
}

/// 10：没配置 provider → 503 `sandbox_not_configured`（6 条接口同一入口）。
#[tokio::test]
async fn sandbox_endpoints_are_503_without_a_provider() {
    let harness = Harness::new(false);
    let workspace = harness.workspace().await;

    for (method, path, body) in [
        ("GET", "sandbox/stats", None),
        ("POST", "start", None),
        ("POST", "stop", None),
        (
            "POST",
            "sandbox/packages",
            Some(json!({"manager": "pip", "packages": ["requests"]})),
        ),
        ("POST", "sandbox/preview-url", Some(json!({"port": 3000}))),
        (
            "POST",
            "sandbox/preview-health",
            Some(json!({"port": 3000})),
        ),
    ] {
        let uri = format!("/api/v1/workspaces/{workspace}/{path}");
        let (status, response) = harness.send(method, &uri, body).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}: {response}"
        );
        assert_eq!(
            code_of(&response),
            "sandbox_not_configured",
            "{path}: {response}"
        );
    }
}

/// 11a：`pip install` 的 argv 形状（`install -- <pkg...>`，cwd=工作区挂载点）。
#[tokio::test]
async fn packages_installs_pip_packages_by_argv() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/packages"),
            Some(json!({"manager": "pip", "packages": ["requests", "flask==3.0"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["manager"], "pip");
    assert_eq!(body["ok"], true);
    assert_eq!(body["exit_code"], 0);

    let requests = harness.sandbox.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].command,
        vec!["pip", "install", "--", "requests", "flask==3.0"],
        "包名是 argv 元素，不拼 shell"
    );
    assert_eq!(requests[0].cwd.as_deref(), Some("/workspace"));
    assert_eq!(requests[0].timeout_ms, 600_000);
}

/// 11b：`npm install` 的 argv 形状。
#[tokio::test]
async fn packages_installs_npm_packages_by_argv() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/packages"),
            Some(json!({"manager": "npm", "packages": ["typescript", "@types/node@20"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = harness.sandbox.requests();
    assert_eq!(
        requests[0].command,
        vec!["npm", "install", "--", "typescript", "@types/node@20"]
    );
}

/// 包名非法（选项注入 / shell 元字符）→ 400，且**没有**落到执行面。
#[tokio::test]
async fn packages_rejects_injectable_names() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;
    for bad in ["--index-url", "flask; rm -rf /", "requests $(id)"] {
        let (status, body) = harness
            .send(
                "POST",
                &format!("/api/v1/workspaces/{workspace}/sandbox/packages"),
                Some(json!({"manager": "pip", "packages": [bad]})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_eq!(code_of(&body), "invalid_package", "{bad}");
    }
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/packages"),
            Some(json!({"manager": "brew", "packages": ["x"]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code_of(&body), "invalid_manager");
    assert!(harness.sandbox.requests().is_empty());
}

/// 12：provider 不支持预览 → 501 `preview_unsupported`，**不伪造 URL**。
#[tokio::test]
async fn preview_url_is_501_when_unsupported() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/preview-url"),
            Some(json!({"port": 3000})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(code_of(&body), "preview_unsupported");
    assert!(body.get("url").is_none(), "不支持的 provider 不能回 url");

    // 健康探测走同一条能力：同样 501（拿宿主端口冒充沙箱端口是错的）。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/preview-health"),
            Some(json!({"port": 3000})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(code_of(&body), "preview_unsupported");
}

/// 支持的 provider：`preview-url` 回 `{url, expires_at}`。
#[tokio::test]
async fn preview_url_returns_the_mapped_url_when_supported() {
    let harness = Harness::with_preview();
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/preview-url"),
            Some(json!({"port": 3000})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["url"], "http://127.0.0.1:3000");
    assert_eq!(body["expires_at"], Value::Null);

    // 0 端口是参数错误，不是"不支持"。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/sandbox/preview-url"),
            Some(json!({"port": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "invalid_port");
}

/// 归属：别人的工作区一律 404（不区分"不存在"与"无权查看"）。
#[tokio::test]
async fn other_users_workspaces_are_404() {
    let harness = Harness::new(true);
    let workspace = harness.workspace().await;
    let response: Response = harness
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/workspaces/{workspace}/start"))
                .header(header::AUTHORIZATION, "Bearer bob-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(harness.sandbox.creates.load(Ordering::SeqCst), 0);
}

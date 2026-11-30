//! 批次 11 契约测试：电脑（机器）27 条路由里的 22 条实现 + 6 条桌面 501。
//!
//! 全部离网：`AppState::builder` 注入内存 `ComputerStore` 与假 `SandboxProvider`，
//! 不碰 docker / daytona / 数据库。假 provider 的 `du` 与「一个工作区目录」足够
//! 覆盖 storage / files-backup 的真实调用路径。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, WorkspaceId};
use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use roostbot_policy::SandboxPolicy;
use roostbot_sandbox::{DesktopError, DesktopInput, DesktopRuntime, DesktopStatus};
use roostbot_store::{ComputerKind, ComputerStatus, ComputerStore, MemoryComputerStore};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";
const ALICE_ID: &str = "user-alice-token";

// ---------------------------------------------------------------- 假 provider

#[derive(Debug)]
struct FakeInner {
    created: u32,
    states: HashMap<String, SandboxState>,
    removed: Vec<String>,
    kind: SandboxProviderKind,
    /// 回答 `df -kP /` 和按目录的 `du -sb`（Daytona 磁盘读数测试）。
    measure: bool,
}

impl Default for FakeInner {
    fn default() -> Self {
        Self {
            created: 0,
            states: HashMap::new(),
            removed: Vec::new(),
            kind: SandboxProviderKind::Docker,
            measure: false,
        }
    }
}

/// 假的生命周期后端：`create` 幂等（同一 workspace_id 同一 handle），状态存在内存里。
#[derive(Debug, Clone, Default)]
struct FakeProvider {
    inner: Arc<Mutex<FakeInner>>,
}

impl FakeProvider {
    fn new() -> Self {
        Self::default()
    }

    fn created(&self) -> u32 {
        self.inner.lock().unwrap().created
    }

    fn removed(&self) -> Vec<String> {
        self.inner.lock().unwrap().removed.clone()
    }

    /// Daytona：`df` / `du` 有读数，kind 允许创建 daytona 机器。
    fn daytona_measuring() -> Self {
        let provider = Self::new();
        let mut inner = provider.inner.lock().unwrap();
        inner.kind = SandboxProviderKind::Daytona;
        inner.measure = true;
        drop(inner);
        provider
    }

    /// 模拟供应商侧把沙箱回收（drift）。
    fn mark_gone(&self, handle: &str) {
        self.inner
            .lock()
            .unwrap()
            .states
            .insert(handle.to_owned(), SandboxState::Gone);
    }
}

#[async_trait]
impl SandboxProvider for FakeProvider {
    fn kind(&self) -> SandboxProviderKind {
        self.inner.lock().unwrap().kind
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(format!("fake-{workspace_id}"), SandboxProviderKind::Docker)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        let handle = format!("fake-{}", spec.workspace_id);
        let mut inner = self.inner.lock().unwrap();
        inner.created += 1;
        inner.states.insert(handle.clone(), SandboxState::Ready);
        Ok(SandboxHandle::new(handle, SandboxProviderKind::Docker))
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .states
            .get(&handle.id)
            .copied()
            .unwrap_or(SandboxState::Gone))
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.inner
            .lock()
            .unwrap()
            .states
            .insert(handle.id.clone(), SandboxState::Stopped);
        Ok(())
    }

    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.stop(handle).await
    }

    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        let mut inner = self.inner.lock().unwrap();
        inner.removed.push(handle.id.clone());
        inner.states.insert(handle.id.clone(), SandboxState::Gone);
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Ok(())
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(json!({ "provider": "fake" }))
    }

    fn classify_error(&self, error: &ExecError) -> SandboxFailureKind {
        classify_exec_error(error)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        if self.inner.lock().unwrap().measure {
            Ok(Arc::new(MeasuringExec))
        } else {
            Ok(Arc::new(FakeExecServer))
        }
    }
}

/// 假执行器：`du` 返回固定大小；`research` 目录里有一个文本文件。
#[derive(Debug)]
struct FakeExecServer;

#[async_trait]
impl ExecServer for FakeExecServer {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        if request.command.first().map(String::as_str) == Some("du") {
            return Ok(ExecResult {
                exit_code: 0,
                stdout: "4096\t/home/agent\n".to_owned(),
                stderr: String::new(),
                duration_ms: 1,
                denial: None,
            });
        }
        Err(ExecError::Unavailable("fake exec 只支持 du".to_owned()))
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Ok(format!("hello from {path}"))
    }

    async fn write_file(
        &self,
        _path: &str,
        _contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        if path.ends_with("/research") {
            return Ok(vec![FileInfo {
                path: format!("{path}/notes.txt"),
                size: 11,
                is_dir: false,
            }]);
        }
        Ok(Vec::new())
    }
}

/// `df -kP /` 给 100MiB 盘（已用 30MiB），根目录 `du` 仍是 4096，`research` 是 2048。
#[derive(Debug)]
struct MeasuringExec;

#[async_trait]
impl ExecServer for MeasuringExec {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let program = request.command.first().map(String::as_str);
        let stdout = match program {
            Some("df") => "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                           overlay 102400 30720 71680 30% /\n"
                .to_owned(),
            Some("du") => {
                let path = request.command.last().map_or("", String::as_str);
                if path.ends_with("/research") {
                    "2048\t/home/daytona/research\n".to_owned()
                } else {
                    "4096\t/home/daytona\n".to_owned()
                }
            }
            _ => return Err(ExecError::Unavailable("measuring exec".to_owned())),
        };
        Ok(ExecResult {
            exit_code: 0,
            stdout,
            stderr: String::new(),
            duration_ms: 1,
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Ok(format!("hello from {path}"))
    }

    async fn write_file(
        &self,
        _path: &str,
        _contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        Ok(())
    }

    async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------- Harness

struct Harness {
    app: Router,
    state: AppState,
    store: Arc<MemoryComputerStore>,
    provider: Arc<FakeProvider>,
    data_dir: tempfile::TempDir,
}

fn test_settings(data_dir: std::path::PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

impl Harness {
    fn new() -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let store = Arc::new(MemoryComputerStore::new());
        let provider = Arc::new(FakeProvider::new());
        let state = AppState::builder(test_settings(data_dir.path().to_path_buf()), None)
            .with_computer_store(store.clone())
            .with_sandbox_provider(provider.clone())
            .build();
        Self {
            app: roostbot_api::router(state.clone()),
            state,
            store,
            provider,
            data_dir,
        }
    }

    /// Daytona 假机 + 可选桌面运行时。没有运行时则桌面接口 501。
    fn daytona(desktop: Option<Arc<dyn DesktopRuntime>>) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let store = Arc::new(MemoryComputerStore::new());
        let provider = Arc::new(FakeProvider::daytona_measuring());
        let mut builder = AppState::builder(test_settings(data_dir.path().to_path_buf()), None)
            .with_computer_store(store.clone())
            .with_sandbox_provider(provider.clone());
        builder = match desktop {
            Some(runtime) => builder.with_desktop_runtime(runtime),
            None => builder.without_desktop_runtime(),
        };
        let state = builder.build();
        Self {
            app: roostbot_api::router(state.clone()),
            state,
            store,
            provider,
            data_dir,
        }
    }

    async fn send_raw(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let raw = body.map(|json| json.to_string().into_bytes());
        let content_type = raw.as_ref().map(|_| "application/json");
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let request = builder
            .body(raw.map_or_else(Body::empty, Body::from))
            .expect("构造请求");
        let response: Response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("响应体必须是 JSON")
        };
        (status, headers, json)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, _headers, json) = self.send_raw(method, uri, token, body).await;
        (status, json)
    }

    async fn create(&self, token: &str, body: Value) -> (StatusCode, Value) {
        let (status, headers, json) = self
            .send_raw("POST", "/api/v1/computers", token, Some(body))
            .await;
        if status == StatusCode::CREATED {
            assert!(
                headers.contains_key(header::CONTENT_LOCATION),
                "201 必须带 Content-Location"
            );
        }
        (status, json)
    }

    async fn create_ok(&self, token: &str, body: Value) -> Value {
        let (status, json) = self.create(token, body).await;
        assert_eq!(status, StatusCode::CREATED, "建机器失败: {json}");
        json
    }

    async fn get(&self, token: &str, id: &str) -> (StatusCode, Value) {
        self.send("GET", &format!("/api/v1/computers/{id}"), token, None)
            .await
    }
}

fn code(body: &Value) -> &str {
    body["detail"]["code"].as_str().unwrap_or_default()
}

async fn set_tier(harness: &Harness, user_id: &str, tier: u32) {
    harness
        .state
        .stores
        .user
        .get_or_create(user_id)
        .await
        .expect("建用户");
    harness
        .state
        .stores
        .user
        .set_plan_tier(user_id, tier)
        .await
        .expect("改套餐");
}

// ---------------------------------------------------------------- 1. 创建 / 状态机

#[tokio::test]
async fn create_computer_reaches_running_and_hides_internal_columns() {
    let harness = Harness::new();
    let (status, body) = harness
        .create(
            ALICE,
            json!({ "name": "我的机器", "kind": "docker", "resource_tier": "standard" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "running", "创建成功应直接 running");
    assert_eq!(body["kind"], "docker");
    assert_eq!(body["is_primary"], true, "第一台自动成为主机器");
    assert_eq!(harness.provider.created(), 1, "create 应调用一次 provider");

    // 内部列不回显（契约 §2）。
    assert!(body.get("provider_ref").is_none(), "provider_ref 不能出现");
    assert!(
        body.get("provider_config").is_none(),
        "provider_config 不能出现"
    );

    // 存储里确实绑定了 provider_ref（证明只隐藏、不丢失）。
    let id: roostbot_core::ComputerId = body["id"].as_str().unwrap().parse().unwrap();
    let record = harness.store.get(ALICE_ID, id).await.unwrap().unwrap();
    assert_eq!(record.status, ComputerStatus::Running);
    assert!(record.provider_ref.is_some());
    assert_eq!(record.kind, ComputerKind::Docker);
}

#[tokio::test]
async fn duplicate_name_is_rejected() {
    let harness = Harness::new();
    harness
        .create_ok(ALICE, json!({ "name": "同一台", "kind": "docker" }))
        .await;
    let (status, body) = harness
        .create(ALICE, json!({ "name": "同一台", "kind": "docker" }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "computer_name_taken");
}

#[tokio::test]
async fn unknown_kind_and_unsupported_tier_are_400() {
    let harness = Harness::new();

    let (status, body) = harness
        .create(ALICE, json!({ "name": "e2b 机器", "kind": "e2b" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "invalid_kind");

    let (status, body) = harness
        .create(
            ALICE,
            json!({ "name": "docker xlarge", "kind": "docker", "resource_tier": "xlarge" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "invalid_tier");
    assert!(
        body["detail"]["supported_tiers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tier| tier == "standard"),
        "错误体应带该 kind 支持的档位: {body}"
    );
}

#[tokio::test]
async fn stop_then_start_and_running_start_conflicts() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "生命周期", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap();

    // running 时 start → 409 invalid_state（带 current）。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/start"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "invalid_state");
    assert_eq!(body["detail"]["current"], "running");

    let (status, body) = harness
        .send("POST", &format!("/api/v1/computers/{id}/stop"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "stopped");
    assert!(body["stopped_at"].is_string(), "stop 应记录 stopped_at");

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/start"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "running");
}

#[tokio::test]
async fn make_primary_cas_allows_one_winner() {
    let harness = Harness::new();
    let first = harness
        .create_ok(ALICE, json!({ "name": "A", "kind": "docker" }))
        .await;
    let second = harness
        .create_ok(ALICE, json!({ "name": "B", "kind": "docker" }))
        .await;
    assert_eq!(first["is_primary"], true);
    assert_eq!(second["is_primary"], false);

    // 并发切到同一台：一个 200，一个 409 primary_conflict。
    let id = second["id"].as_str().unwrap().to_owned();
    let uri = format!("/api/v1/computers/{id}/make-primary");
    let (left, right) = tokio::join!(
        async { harness.send("POST", &uri, ALICE, None).await },
        async { harness.send("POST", &uri, ALICE, None).await },
    );
    let statuses = [left.0, right.0];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1,
        "只能有一个赢家: {statuses:?}"
    );
    let loser = if left.0 == StatusCode::CONFLICT {
        left.1
    } else {
        right.1
    };
    assert_eq!(code(&loser), "primary_conflict");

    // 旧主机器让位（每人恰好一台主机器）。
    let first_id = first["id"].as_str().unwrap();
    let (_, first_view) = harness.get(ALICE, first_id).await;
    assert_eq!(first_view["is_primary"], false);
}

#[tokio::test]
async fn delete_with_workspace_is_conflict_with_ids() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "带工作区", "kind": "docker" }))
        .await;
    let id: roostbot_core::ComputerId = computer["id"].as_str().unwrap().parse().unwrap();
    let workspace = WorkspaceId::now();
    harness.store.bind_workspace(id, workspace, "research");

    let (status, body) = harness
        .send("DELETE", &format!("/api/v1/computers/{id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "computer_has_workspaces");
    assert_eq!(
        body["detail"]["workspace_ids"][0],
        workspace.to_string(),
        "错误体要带绑定的 workspace_ids"
    );

    // 没有绑定的机器可以删；再取 → 404（tombstone 不返回）。
    let other = harness
        .create_ok(ALICE, json!({ "name": "可删", "kind": "docker" }))
        .await;
    let other_id = other["id"].as_str().unwrap();
    let (status, _) = harness
        .send(
            "DELETE",
            &format!("/api/v1/computers/{other_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = harness.get(ALICE, other_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn always_on_respects_plan_quota() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "常开", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap().to_owned();

    // free（tier 0）配额 0：直接 409。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/always-on"),
            ALICE,
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "always_on_quota");

    // standard（tier 1）配额 1：第一台成功，第二台超限。
    set_tier(&harness, ALICE_ID, 1).await;
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/always-on"),
            ALICE,
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["is_always_on"], true);

    let second = harness
        .create_ok(ALICE, json!({ "name": "第二台", "kind": "docker" }))
        .await;
    let second_id = second["id"].as_str().unwrap();
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{second_id}/always-on"),
            ALICE,
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "always_on_quota");
    assert_eq!(body["detail"]["limit"], 1);
}

// ---------------------------------------------------------------- 2. 桌面 / SSH 校验

#[tokio::test]
async fn browser_quality_is_still_unsupported() {
    // 桌面 5 条已在 `feat/desktop-p1` 落地真实现（会话/抢占/截图），
    // 不再断言 501；只有 browser-quality 仍按"不建伪实现"返回 501。
    let harness = Harness::new();
    let (created, body) = harness
        .create(ALICE, json!({ "name": "browser", "kind": "docker" }))
        .await;
    assert_eq!(created, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().expect("创建应回 id").to_owned();
    let (status, body) = harness
        .send(
            Method::POST.as_str(),
            &format!("/api/v1/computers/{id}/browser-quality"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(code(&body), "desktop_unsupported");
}

#[tokio::test]
async fn ssh_spec_must_match_kind() {
    let harness = Harness::new();
    let (status, body) = harness
        .create(ALICE, json!({ "name": "ssh 缺少字段", "kind": "ssh" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "invalid_ssh_spec");

    let (status, body) = harness
        .create(
            ALICE,
            json!({
                "name": "docker 带 ssh",
                "kind": "docker",
                "ssh": { "host": "10.0.0.5", "port": 22, "username": "u", "host_key": "ssh-ed25519 AAAA" }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "invalid_ssh_spec");

    // 合法 ssh 机器：不需要 provider，直接 running；GET /{id}/ssh 只回连接信息。
    let ssh = harness
        .create_ok(
            ALICE,
            json!({
                "name": "自带机",
                "kind": "ssh",
                "ssh": {
                    "host": "10.0.0.5",
                    "port": 2222,
                    "username": "hjx",
                    "host_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestHostKeyBlob"
                }
            }),
        )
        .await;
    assert_eq!(ssh["status"], "running");
    let ssh_id = ssh["id"].as_str().unwrap();
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/{ssh_id}/ssh"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host"], "10.0.0.5");
    assert_eq!(body["port"], 2222);
    assert_eq!(body["username"], "hjx");
    assert!(body["fingerprint"].as_str().unwrap().starts_with("SHA256:"));
    assert!(
        body.get("host_key").is_none(),
        "host_key 原文不回显（只回指纹）"
    );
}

#[tokio::test]
async fn ssh_client_key_is_idempotent_and_never_leaks_private_material() {
    let harness = Harness::new();
    let (status, first) = harness
        .send("GET", "/api/v1/computers/ssh/key", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let public_key = first["public_key"].as_str().unwrap();
    assert!(public_key.starts_with("ssh-ed25519 "), "{public_key}");
    assert!(
        first["fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("SHA256:")
    );
    assert!(
        first["authorized_keys_command"]
            .as_str()
            .unwrap()
            .contains(public_key)
    );

    let (status, second) = harness
        .send("GET", "/api/v1/computers/ssh/key", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        second["public_key"], first["public_key"],
        "两次必须是同一把"
    );

    // 私钥材料（PKCS#8 / 密文）不出现在响应里。
    let rendered = second.to_string();
    assert!(!rendered.contains("PRIVATE KEY"), "{rendered}");
    assert!(!rendered.contains("ciphertext"), "{rendered}");
    assert!(!rendered.contains("private"), "响应里不该有 private 字段");

    // Bob 拿到的是另一把（按用户隔离）。
    let (_, bob_key) = harness
        .send("GET", "/api/v1/computers/ssh/key", BOB, None)
        .await;
    assert_ne!(bob_key["public_key"], first["public_key"]);
}

#[tokio::test]
async fn ssh_pairing_lifecycle_and_probe() {
    let harness = Harness::new();

    // 发起配对（不绑定机器，纯主机信息）。
    let (status, pairing) = harness
        .send(
            "POST",
            "/api/v1/computers/ssh/pairings",
            ALICE,
            Some(json!({ "host": "127.0.0.1", "port": 1, "username": "u" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{pairing}");
    let token = pairing["token"].as_str().unwrap();
    assert_eq!(pairing["status"], "pending");

    let (status, found) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/ssh/pairings/{token}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(found["status"], "pending");

    // 别人的 token → 404（不泄露存在性）。
    let (status, _) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/ssh/pairings/{token}"),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // probe：本机 1 端口没有服务 → 200 + reachable=false。
    let (status, probed) = harness
        .send(
            "POST",
            "/api/v1/computers/ssh/probe",
            ALICE,
            Some(json!({ "host": "127.0.0.1", "port": 1 })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{probed}");
    assert_eq!(probed["reachable"], false);

    // host key 指纹不一致 → 409。
    let (status, body) = harness
        .send(
            "POST",
            "/api/v1/computers/ssh/probe",
            ALICE,
            Some(json!({
                "host": "127.0.0.1",
                "port": 1,
                "host_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAA",
                "expected_fingerprint": "SHA256:not-the-same"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "host_key_mismatch");

    // connect 到不可达主机 → 503 provider_unavailable，状态仍是 pending。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/ssh/pairings/{token}/connect"),
            ALICE,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let (_, found) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/ssh/pairings/{token}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(found["status"], "pending");
}

// ---------------------------------------------------------------- 3. providers / 归属

#[tokio::test]
async fn providers_shape_comes_from_registry() {
    let harness = Harness::new();
    let (status, body) = harness
        .send("GET", "/api/v1/computers/providers", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["default_kind"], "docker");
    let providers = body["providers"].as_array().unwrap();
    let docker = providers
        .iter()
        .find(|item| item["kind"] == "docker")
        .expect("假 provider 是 docker，必须在列表里");
    assert_eq!(docker["available"], true);
    assert_eq!(docker["supports_desktop"], false);
    assert!(
        docker["tiers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tier| tier == "performance")
    );
    assert!(
        providers.iter().any(|item| item["kind"] == "ssh"),
        "自带机是产品能力，必须在列表里"
    );
    assert!(
        !providers.iter().any(|item| item["kind"] == "e2b"),
        "未实现的 provider 不该出现"
    );
}

#[tokio::test]
async fn cross_user_access_is_404() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "Alice 的机器", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap();

    let (status, body) = harness.get(BOB, id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "computer_not_found");

    for action in [
        "start",
        "stop",
        "reconnect",
        "reinstall",
        "always-on",
        "make-primary",
    ] {
        let (status, _) = harness
            .send(
                "POST",
                &format!("/api/v1/computers/{id}/{action}"),
                BOB,
                Some(json!({ "enabled": false })),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "bob 不该能 {action} alice 的机器"
        );
    }

    // 列表按用户隔离。
    let (_, list) = harness.send("GET", "/api/v1/computers", BOB, None).await;
    assert_eq!(list["computers"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn patch_only_changes_name_and_description() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "旧名字", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap();
    harness
        .create_ok(ALICE, json!({ "name": "占用的名字", "kind": "docker" }))
        .await;

    let (status, body) = harness
        .send(
            "PATCH",
            &format!("/api/v1/computers/{id}"),
            ALICE,
            Some(json!({ "name": "新名字", "description": "生产机器" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "新名字");
    assert_eq!(body["description"], "生产机器");
    assert_eq!(body["kind"], "docker");
    assert_eq!(body["resource_tier"], "standard");

    let (status, body) = harness
        .send(
            "PATCH",
            &format!("/api/v1/computers/{id}"),
            ALICE,
            Some(json!({ "name": "占用的名字" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "computer_name_taken");
}

// ---------------------------------------------------------------- 4. storage / backup

#[tokio::test]
async fn storage_reports_du_bytes_and_backup_writes_files() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "备份", "kind": "docker" }))
        .await;
    let id: roostbot_core::ComputerId = computer["id"].as_str().unwrap().parse().unwrap();
    let id_str = computer["id"].as_str().unwrap().to_owned();

    // storage：假 exec 的 du 返回 4096。
    let (status, storage) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/{id_str}/storage"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{storage}");
    assert_eq!(storage["used_bytes"], 4096);
    assert!(storage["quota_bytes"].as_u64().unwrap() > 0);

    // files-backup：绑定一个工作区目录，假 exec 里它有一个 notes.txt。
    harness
        .store
        .bind_workspace(id, WorkspaceId::now(), "research");
    let (status, backup) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id_str}/files-backup"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{backup}");
    let bytes = backup["bytes"].as_u64().unwrap();
    assert!(bytes > 0, "备份必须有内容: {backup}");
    let path = backup["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(path)
            .join("research/notes.txt")
            .exists(),
        "工作区文本文件应被复制到 {path}"
    );
    assert!(
        path.starts_with(harness.data_dir.path().to_str().unwrap()),
        "备份必须落在 data_dir 下"
    );
}

#[tokio::test]
async fn reconnect_recovers_or_reports_provider_unavailable() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "重连", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap().to_owned();
    let provider_ref = harness
        .store
        .get(ALICE_ID, computer["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap()
        .provider_ref
        .unwrap();

    // provider 侧还在：reconnect 成功。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/reconnect"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "running");

    // provider 侧被回收：reconnect → 503 provider_unavailable，行保持 error。
    harness.provider.mark_gone(&provider_ref);
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/reconnect"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code(&body), "provider_unavailable");
    let (_, view) = harness.get(ALICE, &id).await;
    assert_eq!(view["status"], "error");
}

#[tokio::test]
async fn events_stream_emits_status_transition() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "事件", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap().to_owned();

    // 先订阅（拿到 SSE 响应头，流由 axum 立即返回）。
    let request = Request::builder()
        .uri(format!("/api/v1/computers/{id}/events"))
        .header(header::AUTHORIZATION, ALICE)
        .body(Body::empty())
        .unwrap();
    let response = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("SSE 路由不应 panic");
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();

    // 触发一次迁移：running → stopping → stopped。
    let app = harness.app.clone();
    let stop_uri = format!("/api/v1/computers/{id}/stop");
    tokio::spawn(async move {
        let request = Request::builder()
            .method("POST")
            .uri(stop_uri)
            .header(header::AUTHORIZATION, ALICE)
            .body(Body::empty())
            .unwrap();
        let _ = app.oneshot(request).await;
    });

    // 读第一帧。SSE 帧格式：`event: status\ndata: {...}\n\n`。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut data = String::new();
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame())
            .await
            .expect("等 SSE 帧超时")
            .expect("SSE 流不应结束")
            .expect("SSE 帧不应是错误");
        if let Some(chunk) = frame.data_ref() {
            data.push_str(&String::from_utf8_lossy(chunk));
            if data.contains("\"to\":\"stopping\"") {
                break;
            }
        }
    }
    assert!(data.contains("\"from\":\"running\""), "帧内容: {data:?}");
    assert!(data.contains("\"to\":\"stopping\""), "帧内容: {data:?}");
    assert!(data.contains(id.as_str()), "帧必须带 computer_id: {data:?}");
}

#[tokio::test]
async fn reinstall_swaps_provider_ref_and_keeps_history() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "重装", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap().to_owned();
    let computer_uuid: roostbot_core::ComputerId = id.parse().unwrap();
    let before = harness
        .store
        .get(ALICE_ID, computer_uuid)
        .await
        .unwrap()
        .unwrap()
        .provider_ref
        .unwrap();

    // 让 provider 把旧沙箱"换一个 id"：删掉状态表里的记录即可（fake create 复用同名）。
    harness.provider.mark_gone(&before);
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/reinstall"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "running");

    let record = harness
        .store
        .get(ALICE_ID, computer_uuid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.provider_ref.as_deref(), Some(before.as_str()));
    assert_eq!(
        record.provider_config["history"][0]["provider_ref"], before,
        "旧 provider_ref 要写进 history"
    );
    assert!(
        !harness.provider.removed().is_empty(),
        "reinstall 要先 remove 旧沙箱"
    );
}

#[tokio::test]
async fn spec_and_always_on_quota_shape() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "档位", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap();

    // docker 不支持 xlarge → 400 invalid_tier。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/spec"),
            ALICE,
            Some(json!({ "resource_tier": "xlarge" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code(&body), "invalid_tier");

    // 支持 performance；运行中 applies_at 为 null（停机后生效）。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/spec"),
            ALICE,
            Some(json!({ "resource_tier": "performance" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["resource_tier"], "performance");
    assert!(body["applies_at"].is_null(), "运行中不应立即生效");

    let (_, list) = harness.send("GET", "/api/v1/computers", ALICE, None).await;
    assert_eq!(list["computers"][0]["resource_tier"], "performance");
}

#[tokio::test]
async fn missing_computer_is_404_and_bad_id_is_404() {
    let harness = Harness::new();
    let (status, body) = harness
        .get(ALICE, "018f0000-0000-7000-8000-000000000000")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "computer_not_found");

    // 非法 id 也按 404（不泄露解析细节）。
    let (status, _) = harness.get(ALICE, "not-a-uuid").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn create_assigns_default_name_and_tier() {
    let harness = Harness::new();
    let first = harness.create_ok(ALICE, json!({ "kind": "docker" })).await;
    assert_eq!(first["name"], "我的机器");
    assert_eq!(first["resource_tier"], "standard");
    let second = harness.create_ok(ALICE, json!({ "kind": "docker" })).await;
    assert_eq!(second["name"], "我的机器 2", "默认名要避免撞名");
}

/// 脚本化桌面：`active` 报 ready；`unavailable` 把原因原样交给 501。
struct FlagDesktop {
    active: bool,
    unavailable: Option<String>,
}

impl FlagDesktop {
    fn ready() -> Arc<Self> {
        Arc::new(Self {
            active: true,
            unavailable: None,
        })
    }

    fn unavailable(reason: &str) -> Arc<Self> {
        Arc::new(Self {
            active: false,
            unavailable: Some(reason.to_owned()),
        })
    }
}

#[async_trait]
impl DesktopRuntime for FlagDesktop {
    async fn start(&self, _handle: &SandboxHandle) -> Result<(), DesktopError> {
        match &self.unavailable {
            Some(reason) => Err(DesktopError::Unavailable(reason.clone())),
            None => Ok(()),
        }
    }

    async fn status(&self, _handle: &SandboxHandle) -> Result<DesktopStatus, DesktopError> {
        match &self.unavailable {
            Some(reason) => Err(DesktopError::Unavailable(reason.clone())),
            None if self.active => Ok(DesktopStatus::active()),
            None => Ok(DesktopStatus::inactive()),
        }
    }

    async fn screenshot(&self, _handle: &SandboxHandle) -> Result<Vec<u8>, DesktopError> {
        match &self.unavailable {
            Some(reason) => Err(DesktopError::Unavailable(reason.clone())),
            None => Ok(vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        }
    }

    async fn input(
        &self,
        _handle: &SandboxHandle,
        _input: &DesktopInput,
    ) -> Result<(), DesktopError> {
        Ok(())
    }
}

#[tokio::test]
async fn daytona_list_includes_disk_and_a_ready_desktop() {
    let harness = Harness::daytona(Some(FlagDesktop::ready()));
    let computer = harness
        .create_ok(ALICE, json!({ "name": "我的机器", "kind": "daytona" }))
        .await;
    let id = computer["id"].as_str().unwrap();

    let (status, list) = harness.send("GET", "/api/v1/computers", ALICE, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let row = &list["computers"][0];
    let used = 30_720_u64 * 1024;
    let total = 102_400_u64 * 1024;
    let free = 71_680_u64 * 1024;
    assert_eq!(row["disk"]["used_bytes"], used, "{row}");
    assert_eq!(row["disk"]["total_bytes"], total);
    assert_eq!(row["disk"]["free_bytes"], free);
    assert_eq!(row["disk_free_bytes"], free);
    assert!(row["disk"]["level"].as_str().is_some());
    assert!(row["disk"]["measured_at"].as_str().is_some());
    assert_eq!(row["desktop_state"], "ready");
    assert_eq!(row["desktop_transport"], "screenshot");

    harness
        .store
        .bind_workspace(id.parse().unwrap(), WorkspaceId::now(), "research");
    let (status, storage) = harness
        .send(
            "GET",
            &format!("/api/v1/computers/{id}/storage"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{storage}");
    assert_eq!(storage["live"], true, "{storage}");
    assert_eq!(storage["disk"]["used_bytes"], used);
    assert_eq!(storage["disk"]["free_bytes"], free);
    assert_eq!(storage["used_bytes"], 4096, "根目录 du 仍在");
    let workspaces = storage["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["name"], "research");
    assert_eq!(workspaces[0]["bytes"], 2048);
    assert_eq!(storage["other_bytes"], used - 2048);
}

#[tokio::test]
async fn daytona_without_a_desktop_hides_transport_and_takeover_says_why() {
    let reason = "Daytona snapshot 没有 computeruse 桌面。daytonaio/sandbox:0.9.0 没有 X/VNC。";
    let harness = Harness::daytona(Some(FlagDesktop::unavailable(reason)));
    let computer = harness
        .create_ok(ALICE, json!({ "name": "无桌面", "kind": "daytona" }))
        .await;
    let id = computer["id"].as_str().unwrap();

    let (status, detail) = harness
        .send("GET", &format!("/api/v1/computers/{id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert!(detail["disk"]["used_bytes"].as_u64().is_some(), "{detail}");
    assert_eq!(detail["desktop_state"], Value::Null, "{detail}");
    assert_eq!(detail["desktop_transport"], Value::Null);

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/desktop/takeover"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_eq!(body["detail"]["code"], "desktop_unavailable");
    assert_eq!(body["detail"]["message"], reason);
    assert_eq!(body["detail"]["reason"], reason);
}

/// #231 review：reconnect 探活到仍在运行的实例时保留原区间起点与资源快照；
/// `stop` → `start` 之后才开新一段区间（start 必须清掉上一段的 `stopped_at`）。
#[tokio::test]
async fn reconnect_preserves_the_open_interval_start() {
    let harness = Harness::new();
    let computer = harness
        .create_ok(ALICE, json!({ "name": "计费区间", "kind": "docker" }))
        .await;
    let id = computer["id"].as_str().unwrap().to_owned();
    let computer_id = id.parse().unwrap();

    // 钉一个确定的起跑时刻：同一毫秒内 reconnect 不会因为时间戳巧合而“看起来没变”。
    let mut record = harness
        .store
        .get(ALICE_ID, computer_id)
        .await
        .unwrap()
        .unwrap();
    record.provider_config["sandbox_started_at"] = json!("2026-01-01T00:00:00.000Z");
    let before = harness.store.update(&record).await.unwrap();
    assert!(before.provider_config["sandbox_resources"].is_object());

    // provider 侧还在运行：reconnect 只能恢复状态，不能重写这段区间的起点/快照。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/reconnect"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = harness
        .store
        .get(ALICE_ID, computer_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.provider_config["sandbox_started_at"], before.provider_config["sandbox_started_at"],
        "探活仍在运行的实例不能重置计费区间起点"
    );
    assert_eq!(
        after.provider_config["sandbox_resources"], before.provider_config["sandbox_resources"],
        "探活不能改写资源快照"
    );

    // stop 关闭这段区间；start 开新一段：必须清掉 stopped_at，并写新的起点/快照。
    let (status, body) = harness
        .send("POST", &format!("/api/v1/computers/{id}/stop"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stopped = harness
        .store
        .get(ALICE_ID, computer_id)
        .await
        .unwrap()
        .unwrap();
    assert!(stopped.stopped_at.is_some(), "stop 必须记下关闭时刻");

    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/start"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fresh_run = harness
        .store
        .get(ALICE_ID, computer_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        fresh_run.stopped_at.is_none(),
        "start 后必须清掉上一段的 stopped_at，否则 reconnect 会重写起点"
    );
    let fresh_start = fresh_run.provider_config["sandbox_started_at"].clone();

    // 刚 start 的区间再 reconnect：起点必须保持不变。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/computers/{id}/reconnect"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reconnected = harness
        .store
        .get(ALICE_ID, computer_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reconnected.provider_config["sandbox_started_at"], fresh_start,
        "start 后的运行区间被 reconnect 重写了起点"
    );
}

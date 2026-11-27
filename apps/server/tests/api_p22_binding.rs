//! P2.2 阶段 1 契约测试：工作区 ↔ 电脑绑定 + 目录名规则 + 路径。
//!
//! 全部离网：内存 store + 假 provider + 临时 `data_dir`。假 provider 只覆盖
//! **生命周期**（create/state/exec_server），绑定测试不需要真的跑命令。
//!
//! 验收对应关系：
//! 1. 带自己的 `computer_id` 落库；别人的 → 404；
//! 2. 不带 → 主电脑；一台都没有 → 自动建一台；没有 provider → `null`；
//! 3. 大小写不同的同名 → 409 `workspace_name_taken`；
//! 4. 新工作区目录名 = 规范化名字；旧工作区（`dir_name = id`）路径不变；
//! 5. 改名 = 改目录；撞名 / 有 running 回合 / Home → 409；
//! 6. 形状：`computer_id` / `dir_name` 是真值。

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, RunId, Settings, ThreadId, WorkspaceId};
use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";
const ALICE_ID: &str = "user-alice-token";

// ---------------------------------------------------------------- 假 provider

#[derive(Debug, Default)]
struct FakeProvider;

#[async_trait]
impl SandboxProvider for FakeProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Docker
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(format!("fake-{workspace_id}"), SandboxProviderKind::Docker)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        Ok(self.handle_for(&spec.workspace_id))
    }

    async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        Ok(SandboxState::Ready)
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.stop(handle).await
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Ok(())
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(json!({}))
    }

    fn classify_error(&self, error: &ExecError) -> SandboxFailureKind {
        classify_exec_error(error)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::new(NoopExec))
    }
}

#[derive(Debug)]
struct NoopExec;

#[async_trait]
impl ExecServer for NoopExec {
    async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
        Ok(ExecResult {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            denial: None,
        })
    }

    async fn read_file(&self, _path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Ok(String::new())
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
    data_dir: tempfile::TempDir,
}

impl Harness {
    /// `provider = false` 模拟"没有执行面的部署"（本地 / 测试）。
    fn new(provider: bool) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = settings(data_dir.path().to_path_buf());
        let mut builder = AppState::builder(settings, None);
        if provider {
            builder = builder.with_sandbox(Arc::new(FakeProvider));
        } else {
            builder = builder.without_sandbox();
        }
        let state = builder.build();
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            data_dir,
        }
    }

    fn workspaces_dir(&self) -> std::path::PathBuf {
        self.data_dir.path().join("workspaces")
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        let body = match body {
            Some(json) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response: Response = self
            .app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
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

    async fn create(
        &self,
        token: &str,
        name: &str,
        computer_id: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut body = json!({ "name": name });
        if let Some(computer_id) = computer_id {
            body["computer_id"] = json!(computer_id);
        }
        let (status, _, workspace) = self
            .send("POST", "/api/v1/workspaces", token, Some(body))
            .await;
        (status, workspace)
    }

    async fn create_ok(&self, token: &str, name: &str, computer_id: Option<&str>) -> Value {
        let (status, workspace) = self.create(token, name, computer_id).await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
        workspace
    }

    /// 用 `POST /computers` 建一台机器（需要 provider）。
    async fn create_computer(&self, token: &str, name: &str) -> Value {
        let (status, _, computer) = self
            .send(
                "POST",
                "/api/v1/computers",
                token,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建电脑失败: {computer}");
        computer
    }

    async fn computers(&self, token: &str) -> Vec<Value> {
        let (status, _, body) = self.send("GET", "/api/v1/computers", token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["computers"]
            .as_array()
            .expect("computers 必须是数组")
            .clone()
    }

    async fn rename(&self, token: &str, workspace_id: &str, name: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "PUT",
                &format!("/api/v1/workspaces/{workspace_id}"),
                token,
                Some(json!({ "name": name })),
            )
            .await;
        (status, body)
    }

    /// 直接往内存存储种一条**旧格式**工作区：目录名 = id（0016 的回填规则）。
    async fn seed_legacy_workspace(&self, token_user: &str, name: &str) -> Workspace {
        let id = WorkspaceId::now();
        let dir_name = id.to_string();
        let workspace = Workspace {
            id,
            owner_id: token_user.to_owned(),
            name: name.to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            status: WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: dir_name.clone(),
            root_path: self
                .state
                .workspace_root_parts(id, token_user, &dir_name)
                .to_string_lossy()
                .into_owned(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let workspace = self
            .state
            .stores
            .workspace
            .create(workspace)
            .await
            .expect("种旧工作区");
        std::fs::create_dir_all(self.state.workspace_root_parts(id, token_user, &dir_name))
            .expect("建旧目录");
        workspace
    }

    /// 在某个工作区里起一个 running 回合（改名 / 搬家要拒绝）。
    async fn start_running_turn(&self, workspace_id: WorkspaceId) {
        let thread_id = ThreadId::now();
        self.state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    bot_id: None,
                    workspace_id,
                    title: None,
                    parent_thread_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                ALICE_ID,
            )
            .await
            .expect("建线程");
        self.state
            .stores
            .thread
            .begin_run(thread_id, RunId::now())
            .await
            .expect("起回合");
    }
}

fn settings(data_dir: std::path::PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

fn id_of(workspace: &Value) -> String {
    workspace["workspace_id"]
        .as_str()
        .expect("workspace_id")
        .to_owned()
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

fn workspace_uri(id: &str) -> String {
    format!("/api/v1/workspaces/{id}")
}

// ---------------------------------------------------------------- 1. 绑定

#[tokio::test]
async fn create_with_own_computer_pins_it() {
    let harness = Harness::new(true);
    let computer = harness.create_computer(ALICE, "alice-machine").await;
    let computer_id = computer["computer_id"].as_str().expect("computer_id");

    let workspace = harness.create_ok(ALICE, "研究", Some(computer_id)).await;
    assert_eq!(
        workspace["computer_id"], computer_id,
        "computer_id 必须真落库（不能是 null / 推值）"
    );

    // 详情里也是真值。
    let (status, _, detail) = harness
        .send("GET", &workspace_uri(&id_of(&workspace)), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["computer_id"], computer_id);
}

#[tokio::test]
async fn create_with_someone_elses_computer_is_404() {
    let harness = Harness::new(true);
    let alice_computer = harness.create_computer(ALICE, "alice-machine").await;
    let bob_computer = harness.create_computer(BOB, "bob-machine").await;
    let alice_id = alice_computer["computer_id"].as_str().unwrap();
    let bob_id = bob_computer["computer_id"].as_str().unwrap();

    // 别人的机器：404，且不能建出工作区（不泄露存在性）。
    let (status, body) = harness.create(ALICE, "偷用", Some(bob_id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "computer_not_found");

    // 自己的机器照常。
    assert_eq!(
        harness.create(ALICE, "自己的", Some(alice_id)).await.0,
        StatusCode::CREATED
    );

    // 不存在的 uuid 也是 404。
    let (status, _) = harness
        .create(
            ALICE,
            "不存在",
            Some("018f0000-0000-7000-8000-000000000000"),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 2. 主电脑 / 自动建

#[tokio::test]
async fn without_computer_id_uses_the_primary() {
    let harness = Harness::new(true);
    let primary = harness.create_computer(ALICE, "primary").await;
    let second = harness.create_computer(ALICE, "second").await;
    assert_ne!(primary["computer_id"], second["computer_id"]);

    let workspace = harness.create_ok(ALICE, "pr", None).await;
    assert_eq!(
        workspace["computer_id"], primary["computer_id"],
        "不传 computer_id → is_primary 那台"
    );
    assert_eq!(
        harness.computers(ALICE).await.len(),
        2,
        "已有主电脑时不该再建一台"
    );
}

#[tokio::test]
async fn a_user_with_no_computer_gets_one() {
    let harness = Harness::new(true);
    // 只有 FakeProvider 时才可能自动建机器；这里验证"建了且成了主电脑"。
    let workspace = harness.create_ok(BOB, "first", None).await;
    let computers = harness.computers(BOB).await;
    assert_eq!(
        computers.len(),
        1,
        "没有电脑的用户自动建一台: {computers:?}"
    );
    assert_eq!(computers[0]["is_primary"], json!(true));
    assert_eq!(
        workspace["computer_id"], computers[0]["computer_id"],
        "新工作区落在那台自动建的主电脑上"
    );
}

#[tokio::test]
async fn deployments_without_a_provider_leave_computer_id_null() {
    let harness = Harness::new(false);
    let workspace = harness.create_ok(ALICE, "local", None).await;
    assert_eq!(
        workspace["computer_id"],
        Value::Null,
        "没有执行面的部署不伪造电脑"
    );
    // 也不会凭空建机器（没有 provider 时 ComputerService 根本建不出来）。
    assert!(harness.computers(ALICE).await.is_empty());
}

// ---------------------------------------------------------------- 3. 名字唯一

#[tokio::test]
async fn same_name_in_different_case_is_409() {
    let harness = Harness::new(false);
    harness.create_ok(ALICE, "Research", None).await;

    let (status, body) = harness.create(ALICE, "research", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_name_taken");

    // 不同用户互不影响。
    assert_eq!(
        harness.create(BOB, "research", None).await.0,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn reserved_and_empty_names_are_400() {
    let harness = Harness::new(false);
    for (name, reason) in [("home", "reserved"), ("///", "empty")] {
        let (status, body) = harness.create(ALICE, name, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert_eq!(code_of(&body), "workspace_name_invalid");
        assert_eq!(body["detail"]["reason"], reason, "{name}");
    }
}

// ---------------------------------------------------------------- 4. 目录名 / 旧路径

#[tokio::test]
async fn new_workspace_directory_is_the_normalized_name() {
    let harness = Harness::new(false);
    let workspace = harness.create_ok(ALICE, "  My   Research  ", None).await;
    assert_eq!(workspace["name"], "My   Research", "存的是 trim 后的名字");
    assert_eq!(workspace["dir_name"], "My Research", "目录名折叠空白");
    let root = workspace["root_path"].as_str().unwrap();
    assert!(
        root.ends_with("/My Research"),
        "路径最后一段是 dir_name: {root}"
    );
    assert!(std::path::Path::new(root).is_dir(), "目录必须真的建了");
    // 按用户隔离：<data_dir>/workspaces/<owner>/<dir_name>。
    let owner_dir = std::path::Path::new(root).parent().expect("owner 目录");
    assert_eq!(owner_dir.parent().unwrap(), harness.workspaces_dir());
    assert!(
        owner_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("user-alice-token-"),
        "owner 目录带用户 id + 短哈希: {}",
        owner_dir.display()
    );
}

/// **旧工作区路径不变**：`dir_name = id` 的行仍解析到 `<data_dir>/workspaces/<id>`。
#[tokio::test]
async fn legacy_workspace_with_dir_name_equal_to_id_keeps_its_path() {
    let harness = Harness::new(false);
    let legacy = harness.seed_legacy_workspace(ALICE_ID, "legacy").await;
    let legacy_id = legacy.id.to_string();

    let (status, _, detail) = harness
        .send("GET", &workspace_uri(&legacy_id), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["dir_name"], legacy_id, "旧行 dir_name = id");
    assert_eq!(
        detail["root_path"],
        json!(
            harness
                .workspaces_dir()
                .join(&legacy_id)
                .to_string_lossy()
                .into_owned()
        ),
        "旧路径 = <data_dir>/workspaces/<id>，不能因为 P2.2 搬家"
    );

    // 文件接口真的读写这个旧目录（不是别处）。
    let (status, _, _) = harness
        .send(
            "PUT",
            &format!("{}/files/write", workspace_uri(&legacy_id)),
            ALICE,
            Some(json!({ "path": "a.txt", "content": "old" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read_to_string(harness.workspaces_dir().join(&legacy_id).join("a.txt"))
            .expect("旧目录里的文件"),
        "old"
    );
}

#[tokio::test]
async fn new_workspace_is_not_under_its_id() {
    let harness = Harness::new(false);
    let workspace = harness.create_ok(ALICE, "研究", None).await;
    let id = id_of(&workspace);
    assert!(
        !harness.workspaces_dir().join(&id).exists(),
        "新工作区不该再用 id 当目录名"
    );
}

// ---------------------------------------------------------------- 5. 改名 = 搬目录

#[tokio::test]
async fn rename_moves_the_directory() {
    let harness = Harness::new(false);
    let workspace = harness.create_ok(ALICE, "alpha", None).await;
    let id = id_of(&workspace);
    let old_root = workspace["root_path"].as_str().unwrap().to_owned();
    std::fs::write(std::path::Path::new(&old_root).join("keep.txt"), "data").expect("种文件");

    let (status, updated) = harness.rename(ALICE, &id, "beta").await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "beta");
    assert_eq!(updated["dir_name"], "beta");
    let new_root = updated["root_path"].as_str().unwrap();
    assert!(new_root.ends_with("/beta"), "{new_root}");
    assert!(!std::path::Path::new(&old_root).exists(), "旧目录必须消失");
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(new_root).join("keep.txt")).expect("文件"),
        "data",
        "搬家要带上文件"
    );

    // 再读一次详情（走存储，不是响应缓存）。
    let (_, _, detail) = harness.send("GET", &workspace_uri(&id), ALICE, None).await;
    assert_eq!(detail["dir_name"], "beta");
    assert_eq!(detail["root_path"], new_root);
}

#[tokio::test]
async fn rename_to_a_taken_name_is_409_and_keeps_the_directory() {
    let harness = Harness::new(false);
    let first = harness.create_ok(ALICE, "alpha", None).await;
    harness.create_ok(ALICE, "beta", None).await;
    let old_root = first["root_path"].as_str().unwrap().to_owned();

    let (status, body) = harness.rename(ALICE, &id_of(&first), "BETA").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_name_taken");
    assert!(
        std::path::Path::new(&old_root).is_dir(),
        "409 之后旧目录必须还在"
    );
    let (_, _, detail) = harness
        .send("GET", &workspace_uri(&id_of(&first)), ALICE, None)
        .await;
    assert_eq!(detail["dir_name"], "alpha", "409 不改行");
}

#[tokio::test]
async fn rename_with_a_running_turn_is_409_workspace_busy() {
    let harness = Harness::new(false);
    let workspace = harness.create_ok(ALICE, "busy", None).await;
    let id = id_of(&workspace);
    harness
        .start_running_turn(WorkspaceId::from_uuid(
            uuid::Uuid::parse_str(&id).expect("uuid"),
        ))
        .await;

    let (status, body) = harness.rename(ALICE, &id, "busy2").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_busy");
    assert!(
        std::path::Path::new(workspace["root_path"].as_str().unwrap()).is_dir(),
        "409 不搬目录"
    );
}

#[tokio::test]
async fn home_cannot_be_renamed() {
    let harness = Harness::new(false);
    let (status, _, home) = harness
        .send("GET", "/api/v1/workspaces/home", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = harness.rename(ALICE, &id_of(&home), "home2").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "home_immutable");
}

/// 形状：列表也返回真值（不是只有详情）。
#[tokio::test]
async fn list_returns_real_computer_id_and_dir_name() {
    let harness = Harness::new(true);
    let computer = harness.create_computer(ALICE, "machine").await;
    let computer_id = computer["computer_id"].as_str().unwrap();
    let workspace = harness.create_ok(ALICE, "listed", Some(computer_id)).await;

    let (status, _, body) = harness.send("GET", "/api/v1/workspaces", ALICE, None).await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().expect("items");
    let listed = items
        .iter()
        .find(|item| item["workspace_id"] == workspace["workspace_id"])
        .expect("列表里应有这间");
    assert_eq!(listed["computer_id"], computer_id);
    assert_eq!(listed["dir_name"], "listed");
    assert_eq!(body["total"], json!(1), "total/offset 行为不变");
    assert_eq!(body["offset"], json!(0));
}

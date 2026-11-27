//! P2.2 阶段 2 契约测试：工作区跨电脑迁移。
//!
//! 全部离网：内存 store + 一个**在宿主上真跑命令**的假 provider（`HostExec`）。
//! 迁移的执行器是 `roostbot_api::workspace_move::run`；测试直接调它（没有数据库
//! 就没有 worker，端点只负责接单 + 落 move 行）。
//!
//! 验收对应关系：
//! 1. 正常迁移：文件到目标、`computer_id` 更新、源目录删除；
//! 2. 目标不可用 → `failed target_unavailable`，源完整；
//! 3. 有 running 回合 → 409 `workspace_busy`；
//! 4. copying 阶段取消 → `cancelled` + 目标临时目录清理；
//! 5. committing 之后取消 → 409 `not_cancellable`；
//! 6. 重复 POST → 409 `move_in_progress`；
//! 7. 别人的电脑 → 404。

use std::path::{Path, PathBuf};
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
use roostbot_store::ComputerStatus;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";
const ALICE_ID: &str = "user-alice-token";
const BOB_ID: &str = "user-bob-token";

// ---------------------------------------------------------------- 宿主执行器

/// 在宿主上真跑 `sh -c` 的假 provider：迁移要的是真实文件系统语义
/// （tar / base64 / find），只 mock 生命周期不够。
#[derive(Debug, Default)]
struct HostProvider;

#[async_trait]
impl SandboxProvider for HostProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Docker
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(format!("host-{workspace_id}"), SandboxProviderKind::Docker)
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
        Ok(Arc::new(HostExec))
    }
}

#[derive(Debug)]
struct HostExec;

#[async_trait]
impl ExecServer for HostExec {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let Some((program, args)) = request.command.split_first() else {
            return Err(ExecError::Denied("argv 为空".to_owned()));
        };
        let started = std::time::Instant::now();
        let mut command = tokio::process::Command::new(program);
        command.args(args);
        if let Some(cwd) = request.cwd {
            command.current_dir(cwd);
        }
        command
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
            .envs(request.env.iter().map(|(key, value)| (key, value)))
            .stdin(std::process::Stdio::null());
        let output = tokio::time::timeout(
            std::time::Duration::from_millis(request.timeout_ms.max(1_000)),
            command.output(),
        )
        .await
        .map_err(|_| ExecError::Timeout(request.timeout_ms))?
        .map_err(|error| ExecError::Unavailable(error.to_string()))?;
        Ok(ExecResult {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        std::fs::read_to_string(path).map_err(|error| ExecError::Unavailable(error.to_string()))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        std::fs::write(path, contents).map_err(|error| ExecError::Unavailable(error.to_string()))
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(path)
            .map_err(|error| ExecError::Unavailable(error.to_string()))?
            .flatten()
        {
            let meta = entry
                .metadata()
                .map_err(|error| ExecError::Unavailable(error.to_string()))?;
            out.push(FileInfo {
                path: entry.file_name().to_string_lossy().into_owned(),
                size: meta.len(),
                is_dir: meta.is_dir(),
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- Harness

struct Harness {
    app: Router,
    state: AppState,
    data_dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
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
        let state = AppState::builder(settings, None)
            .with_sandbox(Arc::new(HostProvider))
            .build();
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            data_dir,
        }
    }

    /// 机器的根目录（电脑内的 `<root_dir>`）；与 data_dir 分开，避免和工作区目录混。
    fn machine_root(&self, name: &str) -> PathBuf {
        let dir = self.data_dir.path().join("machines").join(name);
        std::fs::create_dir_all(&dir).expect("建机器根目录");
        dir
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

    /// 建一台机器并把 `root_dir` 指到宿主临时目录（真实执行器按它跑命令）。
    async fn computer(&self, token: &str, user: &str, name: &str) -> String {
        let (status, _, computer) = self
            .send(
                "POST",
                "/api/v1/computers",
                token,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建电脑失败: {computer}");
        let id = computer["computer_id"]
            .as_str()
            .expect("computer_id")
            .to_owned();
        let mut record = self
            .state
            .stores
            .computers
            .get(user, id.parse().expect("computer id 是 UUID"))
            .await
            .expect("读电脑")
            .expect("电脑存在");
        record.root_dir = self.machine_root(name).to_string_lossy().into_owned();
        self.state
            .stores
            .computers
            .update(&record)
            .await
            .expect("写电脑根目录");
        id
    }

    async fn computer_record(&self, user: &str, id: &str) -> roostbot_store::ComputerRecord {
        self.state
            .stores
            .computers
            .get(user, id.parse().expect("UUID"))
            .await
            .expect("读电脑")
            .expect("电脑存在")
    }

    async fn create_workspace(&self, name: &str, computer_id: &str) -> Value {
        let (status, _, workspace) = self
            .send(
                "POST",
                "/api/v1/workspaces",
                ALICE,
                Some(json!({ "name": name, "computer_id": computer_id })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {workspace}");
        workspace
    }

    async fn post_move(&self, workspace_id: &str, computer_id: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "POST",
                &format!("/api/v1/workspaces/{workspace_id}/move"),
                ALICE,
                Some(json!({ "computer_id": computer_id })),
            )
            .await;
        (status, body)
    }

    async fn latest_move(&self, workspace_id: &str) -> Value {
        let (status, _, body) = self
            .send(
                "GET",
                &format!("/api/v1/workspaces/{workspace_id}/move"),
                ALICE,
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn cancel(&self, workspace_id: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .send(
                "POST",
                &format!("/api/v1/workspaces/{workspace_id}/move/cancel"),
                ALICE,
                None,
            )
            .await;
        (status, body)
    }

    async fn run_move(&self, move_id: &str) {
        roostbot_api::workspace_move::run(&self.state, move_id.parse().expect("move id 是 UUID"))
            .await
            .expect("迁移执行器不应报存储错误");
    }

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

fn id_of(workspace: &Value) -> String {
    workspace["workspace_id"]
        .as_str()
        .expect("workspace_id")
        .to_owned()
}

fn dir_of(workspace: &Value) -> String {
    workspace["dir_name"].as_str().expect("dir_name").to_owned()
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

fn seed(dir: &Path) {
    std::fs::create_dir_all(dir.join("sub"))
        .unwrap_or_else(|error| panic!("建子目录 {}: {error}", dir.join("sub").display()));
    std::fs::write(dir.join("a.txt"), "hello 迁移\n").expect("写文本");
    std::fs::write(dir.join("sub/b.bin"), [0_u8, 1, 2, 255, 10]).expect("写二进制");
}

/// 1) 正常迁移：文件到目标、computer_id 更新、源目录删除。
#[tokio::test]
async fn move_copies_files_rebinds_and_removes_the_source() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("搬我", &source_id).await;
    let workspace_id = id_of(&workspace);
    let dir_name = dir_of(&workspace);
    let source_root = harness.computer_record(ALICE_ID, &source_id).await.root_dir;
    let target_root = harness.computer_record(ALICE_ID, &target_id).await.root_dir;
    let source_dir = Path::new(&source_root).join(&dir_name);
    seed(&source_dir);
    let before = std::fs::read(source_dir.join("sub/b.bin")).expect("读源文件");

    // 还没有 move 时 GET → null。
    assert_eq!(harness.latest_move(&workspace_id).await, Value::Null);

    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["phase"], "claimed");
    assert_eq!(accepted["source_computer_id"], source_id);
    assert_eq!(accepted["target_computer_id"], target_id);
    let move_id = accepted["move_id"].as_str().expect("move_id").to_owned();

    harness.run_move(&move_id).await;

    let done = harness.latest_move(&workspace_id).await;
    assert_eq!(done["phase"], "done", "{done}");
    assert_eq!(done["error_code"], Value::Null);

    // 文件在目标机（同相对路径），内容逐字节一致。
    let target_dir = Path::new(&target_root).join(&dir_name);
    assert_eq!(
        std::fs::read(target_dir.join("sub/b.bin")).expect("读目标文件"),
        before
    );
    assert_eq!(
        std::fs::read_to_string(target_dir.join("a.txt")).expect("读文本"),
        "hello 迁移\n"
    );
    // 源目录删除。
    assert!(!source_dir.exists(), "提交后源目录必须删除");

    // 工作区绑到目标机，dir_name 不变（迁移不改名字）。
    let (status, _, detail) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["computer_id"], target_id);
    assert_eq!(detail["dir_name"], dir_name);
}

/// 2) 目标不可用 → failed target_unavailable，源完整。
#[tokio::test]
async fn unavailable_target_fails_without_touching_the_source() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    // 目标机进 error：只能 reconnect/reinstall 离开，start 会 409。
    let mut target = harness.computer_record(ALICE_ID, &target_id).await;
    target.status = ComputerStatus::Error;
    harness
        .state
        .stores
        .computers
        .update(&target)
        .await
        .expect("改状态");

    let workspace = harness.create_workspace("源完整", &source_id).await;
    let workspace_id = id_of(&workspace);
    let dir_name = dir_of(&workspace);
    let source_root = harness.computer_record(ALICE_ID, &source_id).await.root_dir;
    let source_dir = Path::new(&source_root).join(&dir_name);
    seed(&source_dir);

    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    harness
        .run_move(accepted["move_id"].as_str().expect("move_id"))
        .await;

    let failed = harness.latest_move(&workspace_id).await;
    assert_eq!(failed["phase"], "failed", "{failed}");
    assert_eq!(failed["error_code"], "target_unavailable");
    assert!(source_dir.join("a.txt").is_file(), "源目录必须完整");
    let (_, _, detail) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(detail["computer_id"], source_id, "失败不改绑定");
}

/// 3) 有 running 回合 → 409 workspace_busy。
#[tokio::test]
async fn a_running_turn_refuses_the_move() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("忙", &source_id).await;
    let workspace_id = id_of(&workspace);
    let workspace_uuid = Uuid::parse_str(&workspace_id).expect("uuid");
    harness
        .start_running_turn(WorkspaceId::from_uuid(workspace_uuid))
        .await;

    let (status, body) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_busy");
    assert_eq!(harness.latest_move(&workspace_id).await, Value::Null);
}

/// 4) copying 阶段取消 → cancelled + 目标临时目录清理。
#[tokio::test]
async fn cancel_during_copying_marks_cancelled_and_cleans_staging() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("取消我", &source_id).await;
    let workspace_id = id_of(&workspace);
    let dir_name = dir_of(&workspace);
    let source_root = harness.computer_record(ALICE_ID, &source_id).await.root_dir;
    let target_root = harness.computer_record(ALICE_ID, &target_id).await.root_dir;
    let source_dir = Path::new(&source_root).join(&dir_name);
    seed(&source_dir);

    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let move_id = accepted["move_id"].as_str().expect("move_id").to_owned();
    let move_uuid: Uuid = move_id.parse().expect("uuid");

    // 模拟"复制已经开始"：claimed → copying，并在目标机留下临时目录。
    harness
        .state
        .stores
        .workspace
        .claim_move(move_uuid, 0)
        .await
        .expect("认领")
        .expect("claimed 应能认领");
    let staging = Path::new(&target_root).join(format!("{dir_name}.move-{move_id}"));
    std::fs::create_dir_all(staging.join(&dir_name)).expect("建临时目录");

    let (status, cancelled) = harness.cancel(&workspace_id).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["phase"], "cancelled");

    // 再跑一次执行器：终态行会顺手清掉目标临时目录（runner 中途死掉也覆盖）。
    harness.run_move(&move_id).await;
    assert!(!staging.exists(), "取消后目标临时目录必须清理");
    assert!(source_dir.join("a.txt").is_file(), "源目录不动");
    assert_eq!(
        harness.latest_move(&workspace_id).await["phase"],
        "cancelled"
    );
}

/// 5) committing 之后取消 → 409 not_cancellable。
#[tokio::test]
async fn cancel_after_committing_is_refused() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("提交中", &source_id).await;
    let workspace_id = id_of(&workspace);

    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let move_uuid: Uuid = accepted["move_id"].as_str().unwrap().parse().unwrap();
    harness
        .state
        .stores
        .workspace
        .claim_move(move_uuid, 0)
        .await
        .expect("认领")
        .expect("copying");
    harness
        .state
        .stores
        .workspace
        .begin_commit(move_uuid)
        .await
        .expect("进入提交")
        .expect("committing");

    let (status, body) = harness.cancel(&workspace_id).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "not_cancellable");
    assert_eq!(
        harness.latest_move(&workspace_id).await["phase"],
        "committing"
    );

    // 收尾：把行置 failed，别把 committing 留给别的用例（内存存储每个 Harness 独立，
    // 这里只是保持"行有终态"的直觉）。
    harness
        .state
        .stores
        .workspace
        .finish_move(
            move_uuid,
            roostbot_store::WorkspaceMovePhase::Failed,
            Some("test_cleanup"),
        )
        .await
        .expect("收尾");
}

/// 6) 重复 POST → 409 move_in_progress。
#[tokio::test]
async fn a_second_move_is_in_progress() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let first_target = harness.computer(ALICE, ALICE_ID, "target-1").await;
    let second_target = harness.computer(ALICE, ALICE_ID, "target-2").await;
    let workspace = harness.create_workspace("重复", &source_id).await;
    let workspace_id = id_of(&workspace);

    assert_eq!(
        harness.post_move(&workspace_id, &first_target).await.0,
        StatusCode::ACCEPTED
    );
    let (status, body) = harness.post_move(&workspace_id, &second_target).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "move_in_progress");
}

/// 7) 别人的电脑 → 404（不泄露存在性）。
#[tokio::test]
async fn someone_elses_computer_is_404() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let bob_id = harness.computer(BOB, BOB_ID, "bob-machine").await;
    let workspace = harness.create_workspace("别碰", &source_id).await;
    let workspace_id = id_of(&workspace);

    let (status, body) = harness.post_move(&workspace_id, &bob_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "computer_not_found");
    assert_eq!(harness.latest_move(&workspace_id).await, Value::Null);
}

/// 额外：迁移进行中改名 → 409 workspace_busy（两个目录动作不能交错）。
#[tokio::test]
async fn rename_during_a_move_is_refused() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("迁移中改名", &source_id).await;
    let workspace_id = id_of(&workspace);
    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");

    let (status, _, body) = harness
        .send(
            "PUT",
            &format!("/api/v1/workspaces/{workspace_id}"),
            ALICE,
            Some(json!({ "name": "新名字" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_busy");
}

/// 额外：同一个目标机 → 409 same_computer；未绑定电脑 → 409 workspace_not_bound。
#[tokio::test]
async fn same_and_unbound_are_refused() {
    let harness = Harness::new();
    let computer = harness.computer(ALICE, ALICE_ID, "only").await;
    let workspace = harness.create_workspace("原地", &computer).await;
    let workspace_id = id_of(&workspace);

    let (status, body) = harness.post_move(&workspace_id, &computer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "same_computer");

    // 没有执行面的部署（这里用 noprovider 的 workspace 行）没有 computer_id。
    let local = harness
        .state
        .stores
        .workspace
        .create(roostbot_protocol::Workspace {
            id: WorkspaceId::now(),
            owner_id: ALICE_ID.to_owned(),
            name: "local".to_owned(),
            description: None,
            access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
            status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: "local".to_owned(),
            root_path: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await
        .expect("种本地工作区");
    let (status, body) = harness.post_move(&local.id.to_string(), &computer).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "workspace_not_bound");
}

/// 额外：目标机目录里同名旧目录（上一次失败的自己）被覆盖，不阻止提交。
#[tokio::test]
async fn a_stale_target_directory_is_replaced() {
    let harness = Harness::new();
    let source_id = harness.computer(ALICE, ALICE_ID, "source").await;
    let target_id = harness.computer(ALICE, ALICE_ID, "target").await;
    let workspace = harness.create_workspace("覆盖", &source_id).await;
    let workspace_id = id_of(&workspace);
    let dir_name = dir_of(&workspace);
    let source_root = harness.computer_record(ALICE_ID, &source_id).await.root_dir;
    let target_root = harness.computer_record(ALICE_ID, &target_id).await.root_dir;
    seed(&Path::new(&source_root).join(&dir_name));
    std::fs::create_dir_all(Path::new(&target_root).join(&dir_name).join("old")).expect("旧目录");

    let (status, accepted) = harness.post_move(&workspace_id, &target_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    harness
        .run_move(accepted["move_id"].as_str().expect("move_id"))
        .await;

    let target_dir = Path::new(&target_root).join(&dir_name);
    assert!(target_dir.join("a.txt").is_file(), "新内容到位");
    assert!(!target_dir.join("old").exists(), "旧目录被替换");
    assert_eq!(harness.latest_move(&workspace_id).await["phase"], "done");
}

//! Provider conformance suite（issue #74）。
//!
//! 一套用例对每个 provider 跑同一组语义；CI 里**永远跑 fake provider**，
//! 真实 provider 用 `#[ignore]` + 环境变量门控：
//!
//! ```bash
//! cargo test -p roostbot-sandbox --test conformance
//! ROOSTBOT_TEST_LOCAL=1 cargo test -p roostbot-sandbox --test conformance -- --ignored local
//! ROOSTBOT_TEST_DOCKER=1 ROOSTBOT_TEST_DOCKER_IMAGE=alpine:3.20 \
//!   cargo test -p roostbot-sandbox --test conformance -- --ignored docker
//! ROOSTBOT_TEST_DAYTONA=1 ROOSTBOT_DAYTONA_API_KEY=... \
//!   cargo test -p roostbot-sandbox --test conformance -- --ignored daytona
//! ```
//!
//! 新 provider 的合并条件：让这套用例（至少 fake 语义）全绿。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState,
};
use roostbot_sandbox::docker::DockerProvider;
use roostbot_sandbox::local::LocalProvider;
use serde_json::Value;

// ---------------------------------------------------------------------------
// 通用用例
// ---------------------------------------------------------------------------

struct Case {
    provider: Arc<dyn SandboxProvider>,
    spec: SandboxSpec,
    /// 沙箱内工作区路径（exec 的 cwd / 文件路径都用它）。
    workspace: String,
    /// 这个 provider 在文件层真的执行 SandboxPolicy（fake/local）。
    enforce_policy: bool,
}

fn request(
    command: &[&str],
    cwd: &str,
    env: Vec<(String, String)>,
    timeout_ms: u64,
) -> ExecRequest {
    ExecRequest {
        command: command.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(cwd.to_owned()),
        env,
        timeout_ms,
        policy: SandboxPolicy::DangerFullAccess,
    }
}

async fn run_case(case: Case) {
    let provider = case.provider;
    let handle = provider.create(case.spec.clone()).await.expect("create");
    assert_eq!(handle.provider, provider.kind());
    assert!(
        provider.supported_kinds().contains(&provider.kind()),
        "supported_kinds 必须包含自己"
    );

    // 幂等：重复 create 必须复用同一台机器。
    let again = provider
        .create(case.spec.clone())
        .await
        .expect("create 幂等");
    assert_eq!(again.id, handle.id);

    assert_eq!(provider.state(&handle).await.unwrap(), SandboxState::Ready);

    let exec = provider.exec_server(&handle).await.expect("exec_server");

    // stdout / exit。
    let out = exec
        .exec(request(
            &["printf", "hello"],
            &case.workspace,
            Vec::new(),
            5_000,
        ))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout, "hello");

    let out = exec
        .exec(request(&["false"], &case.workspace, Vec::new(), 5_000))
        .await
        .unwrap();
    assert_ne!(out.exit_code, 0, "false 必须给出非零退出码");

    // cwd 与 env（provider 必须把两者带到远端/容器）。
    let out = exec
        .exec(request(&["pwd"], &case.workspace, Vec::new(), 5_000))
        .await
        .unwrap();
    assert!(
        out.stdout.trim().ends_with(&case.workspace) || out.stdout.trim() == case.workspace,
        "pwd={:?} 应落在 {:?}",
        out.stdout,
        case.workspace
    );
    let out = exec
        .exec(request(
            &["env"],
            &case.workspace,
            vec![("RB_CONF".to_owned(), "conformance".to_owned())],
            5_000,
        ))
        .await
        .unwrap();
    assert!(
        out.stdout.lines().any(|line| line == "RB_CONF=conformance"),
        "env 没传进执行面: {:?}",
        out.stdout
    );

    // 超时：杀掉执行，返回 Timeout 而不是永远挂着。
    let err = exec
        .exec(request(&["sleep", "5"], &case.workspace, Vec::new(), 200))
        .await
        .expect_err("sleep 5 配 200ms 必须超时");
    assert!(
        matches!(err, ExecError::Timeout(_)),
        "超时应是 ExecError::Timeout，实际 {err:?}"
    );

    // 文件：write → read → list。
    let path = format!("{}/conformance.txt", case.workspace.trim_end_matches('/'));
    exec.write_file(&path, "body-123", &SandboxPolicy::DangerFullAccess)
        .await
        .expect("write_file");
    assert_eq!(
        exec.read_file(&path, &SandboxPolicy::DangerFullAccess)
            .await
            .expect("read_file"),
        "body-123"
    );
    let listed = exec.list(&case.workspace).await.expect("list");
    assert!(
        listed.iter().any(|file| file.path == path && !file.is_dir),
        "list 应包含 {path}: {listed:?}"
    );

    // 路径逃逸：策略型 provider 必须在执行前拒绝。
    if case.enforce_policy {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![case.workspace.clone()],
            network_access: false,
            excluded: Vec::new(),
        };
        let err = exec
            .write_file("/etc/roostbot-conformance-must-not-write", "x", &policy)
            .await
            .expect_err("工作区外写入必须被拒");
        assert!(
            matches!(err, ExecError::Denied(_)),
            "应返回 Denied，实际 {err:?}"
        );
    }

    // 能力探测与实际一致：没有 preview 就是 None（API 回 501），不伪造。
    if let Some(preview) = provider.preview() {
        let _ = preview.preview_url(&handle, 6080).await;
    }
}

// ---------------------------------------------------------------------------
// Fake provider：CI 必跑
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct FakeState {
    machines: BTreeMap<String, SandboxState>,
    files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
struct FakeProvider {
    state: Arc<Mutex<FakeState>>,
}

#[async_trait]
impl SandboxProvider for FakeProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Local
    }
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(workspace_id, self.kind())
    }
    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        self.state
            .lock()
            .unwrap()
            .machines
            .insert(spec.workspace_id.clone(), SandboxState::Ready);
        Ok(self.handle_for(&spec.workspace_id))
    }
    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .machines
            .get(&handle.id)
            .copied()
            .unwrap_or(SandboxState::Gone))
    }
    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.state
            .lock()
            .unwrap()
            .machines
            .insert(handle.id.clone(), SandboxState::Stopped);
        Ok(())
    }
    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Unavailable("fake 不归档".to_owned()))
    }
    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.state.lock().unwrap().machines.remove(&handle.id);
        Ok(())
    }
    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "fake 没有自动停机".to_owned(),
        })
    }
    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(serde_json::json!({ "kind": "fake" }))
    }
    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        roostbot_ports::classify_exec_error(err)
    }
    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::new(FakeExec {
            state: Arc::clone(&self.state),
        }))
    }
}

#[derive(Debug)]
struct FakeExec {
    state: Arc<Mutex<FakeState>>,
}

#[async_trait]
impl ExecServer for FakeExec {
    async fn exec(&self, req: ExecRequest) -> Result<ExecResult, ExecError> {
        let started = std::time::Instant::now();
        let program = req.command.first().map_or("", String::as_str);
        let (exit_code, stdout, stderr) = match program {
            "printf" => (
                0,
                req.command.get(1).cloned().unwrap_or_default(),
                String::new(),
            ),
            "false" => (1, String::new(), String::new()),
            "pwd" => (
                0,
                format!("{}\n", req.cwd.clone().unwrap_or_default()),
                String::new(),
            ),
            "env" => {
                let envs: Vec<String> = req
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect();
                (0, envs.join("\n"), String::new())
            }
            "sleep" => {
                tokio::time::sleep(std::time::Duration::from_millis(req.timeout_ms.min(50))).await;
                return Err(ExecError::Timeout(req.timeout_ms));
            }
            other => (64, String::new(), format!("fake 不支持 {other}\n")),
        };
        Ok(ExecResult {
            exit_code,
            stdout,
            stderr,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        self.state
            .lock()
            .unwrap()
            .files
            .get(path)
            .cloned()
            .ok_or_else(|| ExecError::Unavailable(format!("fake 没有 {path}")))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        if !policy.allows_write(path) {
            return Err(ExecError::Denied(format!("策略不允许写 {path}")));
        }
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.to_owned(), contents.to_owned());
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let state = self.state.lock().unwrap();
        let prefix = format!("{}/", path.trim_end_matches('/'));
        Ok(state
            .files
            .iter()
            .filter(|(name, _)| name.starts_with(&prefix))
            .map(|(name, contents)| FileInfo {
                path: name.clone(),
                size: u64::try_from(contents.len()).unwrap_or(u64::MAX),
                is_dir: false,
            })
            .collect())
    }
}

#[tokio::test]
async fn fake_provider_meets_the_contract() {
    let provider: Arc<dyn SandboxProvider> = Arc::new(FakeProvider::default());
    run_case(Case {
        provider,
        spec: SandboxSpec::new("conformance-fake"),
        workspace: "/fake/ws".to_owned(),
        enforce_policy: true,
    })
    .await;
}

// ---------------------------------------------------------------------------
// 真实 provider：#[ignore] + 环境变量门控
// ---------------------------------------------------------------------------

fn env_on(key: &str) -> bool {
    matches!(
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn host_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

#[tokio::test]
#[ignore = "gate: ROOSTBOT_TEST_LOCAL=1"]
async fn local_provider_meets_the_contract() {
    if !env_on("ROOSTBOT_TEST_LOCAL") {
        eprintln!("skip: 设置 ROOSTBOT_TEST_LOCAL=1");
        return;
    }
    let (dir, ws) = host_workspace();
    let provider = Arc::new(LocalProvider::enabled().with_base_dir(dir.path()));
    let mut spec = SandboxSpec::new("conformance-local");
    spec.mounts = vec![(
        ws.to_string_lossy().into_owned(),
        ws.to_string_lossy().into_owned(),
    )];
    run_case(Case {
        provider,
        spec,
        workspace: ws.to_string_lossy().into_owned(),
        enforce_policy: true,
    })
    .await;
}

#[tokio::test]
#[ignore = "gate: ROOSTBOT_TEST_DOCKER=1（需要 docker daemon 与镜像）"]
async fn docker_provider_meets_the_contract() {
    if !env_on("ROOSTBOT_TEST_DOCKER") {
        eprintln!("skip: 设置 ROOSTBOT_TEST_DOCKER=1");
        return;
    }
    let image =
        std::env::var("ROOSTBOT_TEST_DOCKER_IMAGE").unwrap_or_else(|_| "alpine:3.20".to_owned());
    let (_dir, ws) = host_workspace();
    let provider = Arc::new(DockerProvider::new(image));
    let mut spec = SandboxSpec::new(format!("conformance-docker-{}", std::process::id()));
    spec.mounts = vec![(ws.to_string_lossy().into_owned(), "/workspace".to_owned())];
    run_case(Case {
        provider,
        spec,
        workspace: "/workspace".to_owned(),
        enforce_policy: false,
    })
    .await;
}

#[tokio::test]
#[ignore = "gate: ROOSTBOT_TEST_DAYTONA=1（需要 Daytona key）"]
async fn daytona_provider_meets_the_contract() {
    if !env_on("ROOSTBOT_TEST_DAYTONA") {
        eprintln!("skip: 设置 ROOSTBOT_TEST_DAYTONA=1");
        return;
    }
    let settings = roostbot_sandbox::SandboxSettings::from_env();
    assert!(
        !settings.daytona.api_key.is_empty(),
        "需要 ROOSTBOT_DAYTONA_API_KEY"
    );
    let (_dir, ws) = host_workspace();
    let provider = Arc::new(
        roostbot_sandbox::daytona::DaytonaProvider::new(
            settings.daytona.api_key.clone(),
            settings.daytona.base_url.clone(),
        )
        .with_snapshot(settings.daytona.snapshot.clone())
        .with_root(settings.daytona.root.clone()),
    );
    let mapped = provider
        .map_path(&ws)
        .unwrap_or_else(|| settings.daytona.root.clone());
    let mut spec = SandboxSpec::new(format!("conformance-daytona-{}", std::process::id()));
    spec.mounts = vec![(ws.to_string_lossy().into_owned(), mapped.clone())];
    spec.ready_timeout_ms = 300_000;
    run_case(Case {
        provider,
        spec,
        workspace: mapped,
        enforce_policy: false,
    })
    .await;
}

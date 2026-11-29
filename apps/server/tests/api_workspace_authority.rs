//! 远端 provider 的工作区权威契约测试（issue #174，方案 A）。
//!
//! 全部**离网、离 docker**：注入一个 `kind = daytona` 的假 provider，它返回一个
//! **内存文件系统**执行器，所以断言的是"HTTP 文件面读写的是沙箱里的树"这个行为
//! 形状，不是真实 Daytona 容器。
//!
//! 覆盖的验收线（issue #174）：
//! - HTTP 写文件 → 沙箱收到映射后的路径，宿主目录不再被写；
//! - 回合里写进沙箱的文件 → HTTP 列表/读取立刻可见（同一个根）；
//! - `.agents/*` 仍走宿主 CompositeFs 挂载点，**不进沙箱**；
//! - 备份/状态/恢复只认宿主，远端 provider 下明确 501 而不是假成功；
//! - 未配置 provider（local）行为不变：还是写宿主目录。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, router};
use roostbot_core::{Env, Settings};
use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxHandle, SandboxProvider,
    SandboxProviderKind, SandboxSpec, SandboxState,
};
use roostbot_policy::SandboxPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const ALICE_ID: &str = "user-alice-token";

/// 内存沙箱：HTTP 面写进来的文件必须落在这里（而不是宿主）。
#[derive(Debug, Default)]
struct InMemorySandbox {
    /// 沙箱内绝对路径 → 内容。
    files: Mutex<BTreeMap<String, String>>,
    /// 沙箱内存在的目录（写入时补齐父目录）。
    dirs: Mutex<BTreeSet<String>>,
    /// 每次 `write_file` 的 `(沙箱路径, 内容)`，供断言"宿主没收到"。
    writes: Mutex<Vec<(String, String)>>,
}

impl InMemorySandbox {
    fn put(&self, path: &str, content: &str) {
        self.add_parent_dirs(path);
        self.files
            .lock()
            .expect("沙箱锁未被毒化")
            .insert(path.to_owned(), content.to_owned());
    }

    fn content(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .expect("沙箱锁未被毒化")
            .get(path)
            .cloned()
    }

    fn writes(&self) -> Vec<(String, String)> {
        self.writes.lock().expect("沙箱锁未被毒化").clone()
    }

    /// 沙箱里出现过的全部路径（断言 `.agents/**` 没有被同步进来）。
    fn paths(&self) -> Vec<String> {
        self.files
            .lock()
            .expect("沙箱锁未被毒化")
            .keys()
            .cloned()
            .collect()
    }

    fn add_parent_dirs(&self, path: &str) {
        let Some((parent, _)) = path.rsplit_once('/') else {
            return;
        };
        let mut dirs = self.dirs.lock().expect("沙箱锁未被毒化");
        let mut current = parent.to_owned();
        while !current.is_empty() {
            dirs.insert(current.clone());
            let Some((next, _)) = current.rsplit_once('/') else {
                break;
            };
            current = next.to_owned();
        }
    }

    /// 立即子项（`FileInfo.path` 是完整沙箱路径，与真实 provider 的 `/files` 一致）。
    fn children(&self, dir: &str) -> Vec<FileInfo> {
        let dir = dir.trim_end_matches('/');
        let prefix = format!("{dir}/");
        let files = self.files.lock().expect("沙箱锁未被毒化");
        let dirs = self.dirs.lock().expect("沙箱锁未被毒化");
        let mut children: BTreeMap<String, bool> = BTreeMap::new();
        for path in files.keys().chain(dirs.iter()) {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let first = rest.split('/').next().unwrap_or(rest);
            if first.is_empty() {
                continue;
            }
            let child = format!("{prefix}{first}");
            let is_dir = dirs.contains(&child)
                || files
                    .keys()
                    .any(|inner| inner.starts_with(&format!("{child}/")));
            children.insert(child, is_dir);
        }
        children
            .into_iter()
            .map(|(path, is_dir)| FileInfo {
                size: files.get(&path).map_or(0, |raw| raw.len() as u64),
                path,
                is_dir,
            })
            .collect()
    }
}

#[async_trait]
impl ExecServer for InMemorySandbox {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        // `SandboxFs::remove` 只发 `sh -c 'rm/rmdir -- "$1"' roostbot <path>`；
        // 其它命令本测试不需要，明确报不可用而不是假装成功。
        let is_remove = request
            .command
            .get(2)
            .is_some_and(|script| script.contains("rmdir"));
        if !is_remove {
            return Err(ExecError::Unavailable("测试不执行命令".to_owned()));
        }
        let path = request
            .command
            .last()
            .cloned()
            .ok_or_else(|| ExecError::Unavailable("缺少删除路径".to_owned()))?;
        let mut files = self.files.lock().expect("沙箱锁未被毒化");
        let removed = files.remove(&path).is_some();
        if removed {
            return Ok(ok_exec());
        }
        let mut dirs = self.dirs.lock().expect("沙箱锁未被毒化");
        let missing = !dirs.remove(&path);
        if missing {
            return Ok(ExecResult {
                exit_code: 1,
                stdout: String::new(),
                stderr: "No such file or directory".to_owned(),
                duration_ms: 1,
                denial: None,
            });
        }
        Ok(ok_exec())
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        self.content(path)
            .ok_or_else(|| ExecError::Unavailable(format!("沙箱里没有 {path}")))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        self.writes
            .lock()
            .expect("沙箱锁未被毒化")
            .push((path.to_owned(), contents.to_owned()));
        self.put(path, contents);
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        Ok(self.children(path))
    }
}

fn ok_exec() -> ExecResult {
    ExecResult {
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
        duration_ms: 1,
        denial: None,
    }
}

/// `kind = daytona` 的假 provider：每次 `create` 都复用同一个内存沙箱。
#[derive(Debug)]
struct FakeDaytonaProvider {
    sandbox: Arc<InMemorySandbox>,
}

#[async_trait]
impl SandboxProvider for FakeDaytonaProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Daytona
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(format!("fake-daytona-{workspace_id}"), self.kind())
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

    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: roostbot_exec::SandboxFailureKind::Fatal,
            message: "fake provider 没有 archive".to_owned(),
        })
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: roostbot_exec::SandboxFailureKind::Fatal,
            message: "fake provider 没有 idle 停机".to_owned(),
        })
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(json!({ "provider": "fake-daytona" }))
    }

    fn classify_error(&self, err: &ExecError) -> roostbot_exec::SandboxFailureKind {
        roostbot_exec::classify_exec_error(err)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::clone(&self.sandbox) as Arc<dyn ExecServer>)
    }
}

struct Harness {
    app: axum::Router,
    /// `None` = 没有执行面（local 行为）。
    sandbox: Option<Arc<InMemorySandbox>>,
    data_dir: tempfile::TempDir,
}

impl Harness {
    fn with_daytona() -> Self {
        let sandbox = Arc::new(InMemorySandbox::default());
        let provider = Arc::new(FakeDaytonaProvider {
            sandbox: Arc::clone(&sandbox),
        });
        let (app, data_dir) = build(Some(provider));
        Self {
            app,
            sandbox: Some(sandbox),
            data_dir,
        }
    }

    fn local() -> Self {
        let (app, data_dir) = build(None);
        Self {
            app,
            sandbox: None,
            data_dir,
        }
    }

    fn sandbox(&self) -> &Arc<InMemorySandbox> {
        self.sandbox
            .as_ref()
            .expect("这个用例必须配置远端 provider")
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, ALICE);
        let raw = body.map(|body| body.to_string().into_bytes());
        if raw.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(raw.map_or_else(Body::empty, Body::from))
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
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

    /// 建工作区；返回 `(id, 宿主 root_path, dir_name)`。
    async fn workspace(&self) -> (String, PathBuf, String) {
        let (status, body) = self
            .send(
                "POST",
                "/api/v1/workspaces",
                Some(json!({ "name": "authority" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建工作区失败: {body}");
        (
            body["id"].as_str().expect("workspace id").to_owned(),
            PathBuf::from(body["root_path"].as_str().expect("root_path")),
            body["dir_name"].as_str().expect("dir_name").to_owned(),
        )
    }

    async fn write(&self, workspace: &str, path: &str, content: &str) -> Value {
        let (status, body) = self
            .send(
                "PUT",
                &format!("/api/v1/workspaces/{workspace}/files/write"),
                Some(json!({ "path": path, "content": content })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "写文件失败: {body}");
        body
    }

    async fn list_files(&self, workspace: &str, path: &str) -> Vec<String> {
        let (status, body) = self
            .send(
                "GET",
                &format!("/api/v1/workspaces/{workspace}/files?path={path}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "列目录失败: {body}");
        body["files"]
            .as_array()
            .expect("files 是数组")
            .iter()
            .map(|file| file.as_str().expect("文件路径").to_owned())
            .collect()
    }
}

fn build(provider: Option<Arc<dyn SandboxProvider>>) -> (axum::Router, tempfile::TempDir) {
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
    let builder = AppState::builder(settings, None);
    let builder = match provider {
        Some(provider) => builder.with_sandbox(provider),
        None => builder.without_sandbox(),
    };
    (router(builder.build()), data_dir)
}

/// 从第一次沙箱写入推出工作区在沙箱里的根（避免测试写死
/// `ROOSTBOT_DAYTONA_ROOT`，CI 可能覆盖它）。
fn sandbox_root_of(sandbox: &InMemorySandbox, anchor: &str) -> String {
    let writes = sandbox.writes();
    let (path, _) = writes
        .iter()
        .find(|(path, _)| path.ends_with(anchor))
        .unwrap_or_else(|| panic!("沙箱没收到 {anchor} 的写入: {writes:?}"));
    path.strip_suffix(anchor)
        .expect("锚点文件路径")
        .trim_end_matches('/')
        .to_owned()
}

/// HTTP 文件面（列表 / 读 / 写 / 删 / 单次上传）读写的是**沙箱**，宿主不再被写。
#[tokio::test]
async fn http_file_surface_reads_and_writes_the_sandbox() {
    let harness = Harness::with_daytona();
    let (workspace, host_root, dir_name) = harness.workspace().await;
    let sandbox = harness.sandbox();

    harness.write(&workspace, "probe-path.txt", "hi-api").await;
    let root = sandbox_root_of(sandbox, "probe-path.txt");
    assert!(
        root.ends_with(&dir_name),
        "沙箱根应按工作区目录名分层: {root} / {dir_name}"
    );
    assert_eq!(
        sandbox
            .content(&format!("{root}/probe-path.txt"))
            .as_deref(),
        Some("hi-api"),
        "HTTP 写入必须进沙箱"
    );
    assert!(
        !host_root.join("probe-path.txt").exists(),
        "远端 provider 下宿主不再保存工作区副本: {}",
        host_root.display()
    );

    // 回合文件工具写进沙箱的文件，HTTP 列表立刻能看到（同一棵沙箱树）。
    let listing = harness.list_files(&workspace, ".").await;
    assert!(
        listing.contains(&"probe-path.txt".to_owned()),
        "文件面板列表应来自沙箱: {listing:?}"
    );
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace}/files/read?path=probe-path.txt"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "读文件失败: {body}");
    assert_eq!(body["content"], "hi-api");
    assert_eq!(body["path"], "probe-path.txt");

    // 单次上传同一条路。
    let (status, body) = harness
        .send(
            "POST",
            &format!("/api/v1/workspaces/{workspace}/files/upload"),
            Some(json!({ "path": "uploaded.txt", "content_base64": "aGktdXBsb2Fk" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "上传失败: {body}");
    assert_eq!(
        sandbox.content(&format!("{root}/uploaded.txt")).as_deref(),
        Some("hi-upload"),
        "单次上传也必须进沙箱"
    );

    // 删除也走沙箱（`SandboxFs::remove` 经执行器删文件）。
    let (status, body) = harness
        .send(
            "DELETE",
            &format!("/api/v1/workspaces/{workspace}/files?path=probe-path.txt"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "删除失败: {body}");
    assert!(
        sandbox.content(&format!("{root}/probe-path.txt")).is_none(),
        "删除必须作用在沙箱文件上"
    );
}

/// 回合里写进沙箱的文件，HTTP 文件面立刻可见；宿主目录始终没有这个文件。
///
/// 回合文件工具与 HTTP 文件面共用同一个 `workspace_composite_fs` 默认后端，
/// 所以这里直接按同一映射写沙箱即可代表"回合写"。
#[tokio::test]
async fn turn_written_file_is_visible_to_the_http_file_surface() {
    let harness = Harness::with_daytona();
    let (workspace, host_root, _) = harness.workspace().await;
    let sandbox = harness.sandbox();

    // 先做一次 HTTP 写，拿到沙箱根（等价于回合第一次解析执行器后拿到的映射）。
    harness.write(&workspace, "anchor.txt", "anchor").await;
    let root = sandbox_root_of(sandbox, "anchor.txt");
    sandbox.put(&format!("{root}/probe-turn.txt"), "hi-turn");

    let listing = harness.list_files(&workspace, ".").await;
    assert!(
        listing.contains(&"probe-turn.txt".to_owned()),
        "回合写的文件要在 HTTP 列表里: {listing:?}"
    );
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace}/files/read?path=probe-turn.txt"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["content"], "hi-turn");
    assert!(
        !host_root.join("probe-turn.txt").exists(),
        "宿主没有这个文件（沙箱是权威）"
    );
}

/// `.agents/*` 仍由宿主 CompositeFs 挂载点承接：HTTP 能读写，但**不进沙箱**。
#[tokio::test]
async fn agents_memory_stays_on_the_host_and_never_enters_the_sandbox() {
    let harness = Harness::with_daytona();
    let (workspace, host_root, _) = harness.workspace().await;
    let sandbox = harness.sandbox();

    harness
        .write(&workspace, ".agents/user/pref.md", "用户偏好")
        .await;
    harness
        .write(&workspace, ".agents/workspace/plan.md", "工作区计划")
        .await;

    // 宿主上的两处记忆落点。
    assert!(
        harness
            .data_dir
            .path()
            .join("memory")
            .join(ALICE_ID)
            .join("pref.md")
            .is_file(),
        "用户记忆应在宿主 <data_dir>/memory/<user> 下"
    );
    assert!(
        host_root.join(".agents/workspace/plan.md").is_file(),
        "工作区记忆应在宿主工作区 .agents/workspace 下"
    );

    // 沙箱里一个 `.agents` 写入都不该有：记忆/技能不走沙箱。
    let sandbox_writes = sandbox.writes();
    assert!(
        sandbox_writes.is_empty(),
        "`.agents` 写入不能进沙箱: {sandbox_writes:?}"
    );
    assert!(
        !sandbox
            .paths()
            .iter()
            .any(|path| path.contains("/.agents/")),
        "沙箱里不能出现 `.agents` 路径: {:?}",
        sandbox.paths()
    );

    // 但 HTTP 面仍然看得见三块记忆挂载点（读的是宿主）。
    let (status, body) = harness
        .send(
            "GET",
            &format!("/api/v1/workspaces/{workspace}/files?path=.agents"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries: Vec<&str> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    assert!(entries.contains(&"user"), "{entries:?}");
    assert!(entries.contains(&"workspace"), "{entries:?}");
    assert!(entries.contains(&"skills"), "{entries:?}");
}

/// 没有执行面（local）的部署行为不变：默认后端还是宿主目录。
#[tokio::test]
async fn local_provider_still_writes_the_host() {
    let harness = Harness::local();
    let (workspace, host_root, _) = harness.workspace().await;

    harness.write(&workspace, "local.txt", "hi-local").await;
    assert_eq!(
        std::fs::read_to_string(host_root.join("local.txt")).expect("local 写宿主持久化"),
        "hi-local"
    );
    assert!(
        harness
            .list_files(&workspace, ".")
            .await
            .contains(&"local.txt".to_owned()),
        "local 列表仍从宿主目录来"
    );
}

/// 备份 / 状态 / 恢复只认宿主目录：远端 provider 下明确 501，而不是返回
/// "成功但漏掉沙箱文件"的假备份（CodeRabbit #174 review major）。
#[tokio::test]
async fn backup_endpoints_refuse_on_remote_provider() {
    let harness = Harness::with_daytona();
    let (workspace, _host_root, _) = harness.workspace().await;

    let cases = [
        (
            "POST",
            format!("/api/v1/workspaces/{workspace}/files/backup"),
            None,
        ),
        (
            "GET",
            format!("/api/v1/workspaces/{workspace}/files/backup-status"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/workspaces/{workspace}/files/restore-choice"),
            Some(json!({ "choice": "empty_folder" })),
        ),
    ];
    for (method, uri, body) in cases {
        let (status, body) = harness.send(method, &uri, body).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}: {body}");
        assert_eq!(
            body["detail"]["code"], "workspace_backup_unsupported",
            "{uri}: {body}"
        );
    }
}

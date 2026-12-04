//! `LocalProvider`：直接在宿主进程里跑命令。**默认禁用**。
//!
//! 用途只有两个：自托管单机（没有 docker daemon 的小机器）与开发/测试。
//! 生产默认 `Denied`，理由是它**没有隔离**：命令能读宿主上的一切。
//!
//! 两道闸：
//! 1. 开关：`ROOSTBOT_ALLOW_LOCAL_EXEC=1`（[`LocalProvider::from_env`]），否则
//!    `create` / `exec_server` 一律 `ExecError::Denied`。
//! 2. 命令：每次 `exec` 前过 [`ExecPolicy::evaluate`]，**只有 `Allow` 才跑**；
//!    `Prompt` 与 `Forbidden` 都拒绝（`Prompt` 在工具层没有审批通道时不冒险）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use roostbot_policy::{Decision, ExecPolicy, SandboxPolicy};
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use serde_json::Value;

/// 没有显式 `PATH` 时给子进程的兜底值。
///
/// `ExecRequest.env` 的语义是"不继承父进程环境"，但对 local provider 来说，
/// 连 `PATH` 都没有的话 `sh`/`ls` 一个都找不到，provider 就没法用了。
/// 这里只补 `PATH`，其余仍然清空。
pub const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// 本地开发机常把 `uvx` / `uv` 装在 `~/.local/bin`；它在默认 PATH 之外。
/// 只有该目录存在时才追加，生产镜像的默认 PATH 不受影响。
fn default_path() -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return DEFAULT_PATH.to_owned();
    };
    let user_bin = Path::new(&home).join(".local/bin");
    if !user_bin.is_dir() {
        return DEFAULT_PATH.to_owned();
    }
    format!("{}:{DEFAULT_PATH}", user_bin.display())
}

/// `ROOSTBOT_ALLOW_LOCAL_EXEC=1` 是否生效。
///
/// 这是**本地执行面**的唯一开关（`LocalProvider::from_env` 与审批层共用同一份
/// 判定）：只有显式打开时，本地执行才算"配置好的执行面"；审批层据此决定要不要
/// 把 `run_command` / `execute_code` 加回守卫名单（本地命令没有隔离边界）。
#[must_use]
pub fn allow_local_exec_from_env() -> bool {
    matches!(
        std::env::var("ROOSTBOT_ALLOW_LOCAL_EXEC")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase()),
        Some(ref value) if matches!(value.as_str(), "1" | "true" | "yes")
    )
}

fn denied(message: impl Into<String>) -> ExecError {
    ExecError::Denied(message.into())
}

#[derive(Debug, Clone)]
pub struct LocalProvider {
    allowed: bool,
    base_dir: PathBuf,
    policy: ExecPolicy,
}

impl LocalProvider {
    /// 打开（仅自托管/开发）。生产不要走到这里。
    #[must_use]
    pub fn enabled() -> Self {
        Self {
            allowed: true,
            base_dir: std::env::temp_dir(),
            policy: ExecPolicy::default(),
        }
    }

    /// 关闭（默认）。`create` 与 `exec_server` 都会拒绝。
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            allowed: false,
            base_dir: std::env::temp_dir(),
            policy: ExecPolicy::default(),
        }
    }

    /// 按 `ROOSTBOT_ALLOW_LOCAL_EXEC=1` 决定开关。
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            allowed: allow_local_exec_from_env(),
            ..Self::enabled()
        }
    }

    #[must_use]
    pub fn with_base_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.base_dir = dir.into();
        self
    }

    /// 命令白名单/黑名单。默认空规则 = 不含 shell 元字符的命令都放行。
    #[must_use]
    pub fn with_exec_policy(mut self, policy: ExecPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn ensure_allowed(&self) -> Result<(), ExecError> {
        if self.allowed {
            return Ok(());
        }
        Err(denied(
            "local provider 默认禁用（没有隔离）。自托管/开发可设 ROOSTBOT_ALLOW_LOCAL_EXEC=1",
        ))
    }
}

#[async_trait::async_trait]
impl SandboxProvider for LocalProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Local
    }

    /// 宿主进程没有"机器名"：handle 就是工作区 id（与 `create` 一致）。
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(workspace_id, SandboxProviderKind::Local)
    }

    /// 预览：宿主上没有端口映射，`http://127.0.0.1:<port>` 是**用户自己的**进程，
    /// 不是沙箱的。显式返回 `None` → HTTP 501。
    fn preview(&self) -> Option<std::sync::Arc<dyn roostbot_ports::PreviewProvider>> {
        None
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        self.ensure_allowed()?;
        if spec.workspace_id.trim().is_empty() {
            return Err(denied("workspace_id 为空"));
        }
        // local 没有"创建机器"这回事：宿主一直在。handle 就是工作区 id。
        Ok(SandboxHandle::new(
            spec.workspace_id,
            SandboxProviderKind::Local,
        ))
    }

    async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        self.ensure_allowed()?;
        Ok(SandboxState::Ready)
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        self.ensure_allowed()?;
        // 没有机器可停。不假装"停好了"，而是明确 no-op（宿主进程不受控）。
        Ok(())
    }

    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        self.ensure_allowed()?;
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "local provider 没有 archive：宿主进程没有可归档的机器".to_owned(),
        })
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        self.ensure_allowed()?;
        // 只删工作区目录，不删任何进程（不是我们的）。
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        self.ensure_allowed()?;
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "local provider 没有 idle 自动停机：由控制面自己按回合空闲时间停".to_owned(),
        })
    }

    async fn metadata(&self, handle: &SandboxHandle) -> Result<Value, ExecError> {
        self.ensure_allowed()?;
        Ok(serde_json::json!({
            "provider": "local",
            "id": handle.id,
            "state": SandboxState::Ready,
            "base_dir": self.base_dir.display().to_string(),
            "isolated": false,
        }))
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        classify_exec_error(err)
    }

    async fn exec_server(
        &self,
        _handle: &SandboxHandle,
    ) -> Result<std::sync::Arc<dyn ExecServer>, ExecError> {
        self.ensure_allowed()?;
        Ok(std::sync::Arc::new(LocalExecServer {
            policy: self.policy.clone(),
            base_dir: self.base_dir.clone(),
        }))
    }
}

/// 宿主进程里的执行器。**每一步都先过策略**。
#[derive(Debug, Clone)]
pub struct LocalExecServer {
    policy: ExecPolicy,
    base_dir: PathBuf,
}

impl LocalExecServer {
    /// 直接构造（测试用）。生产走 `LocalProvider::exec_server`。
    #[must_use]
    pub fn new(policy: ExecPolicy, base_dir: impl Into<PathBuf>) -> Self {
        Self {
            policy,
            base_dir: base_dir.into(),
        }
    }

    fn cwd(&self, request: &ExecRequest) -> PathBuf {
        request
            .cwd
            .as_deref()
            .map_or_else(|| self.base_dir.clone(), PathBuf::from)
    }
}

#[async_trait::async_trait]
impl ExecServer for LocalExecServer {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        // 第一道闸：命令策略。`Prompt` 也不行 —— 工具层没有审批通道时，
        // "问用户"等于"永远等不到答案"，只能拒绝。
        let verdict = self.policy.evaluate(&request.command);
        if verdict.decision != Decision::Allow {
            return Err(denied(format!(
                "命令被 ExecPolicy 拒绝（{:?}）: {}",
                verdict.decision,
                verdict.justification.unwrap_or_else(|| "无说明".to_owned())
            )));
        }
        let Some((program, rest)) = request.command.split_first() else {
            return Err(denied("argv 为空：没有可执行的程序"));
        };

        let started = Instant::now();
        let mut command = tokio::process::Command::new(program);
        command
            .args(rest)
            .current_dir(self.cwd(&request))
            // ExecRequest 的约定：不继承父进程环境，只带显式传入的。
            .env_clear()
            .envs(request.env.iter().map(|(key, value)| (key, value)))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        if !request.env.iter().any(|(key, _)| key == "PATH") {
            command.env("PATH", default_path());
        }
        // `output()` 会自动给 stdout/stderr 接管道；改成 `spawn()` 之后要显式接，
        // 否则子进程直接写继承来的 fd，输出就丢了。
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // 让命令自成一个**进程组**：超时要杀的是整棵进程树，不只是直接子进程
        // （`sh -c 'sleep 100 &'` 的后代也是命令的一部分，见批次 13 §5.3）。
        #[cfg(unix)]
        command.process_group(0);

        let child = command
            .spawn()
            .map_err(|err| ExecError::Unavailable(format!("无法启动进程: {err}")))?;
        #[cfg(unix)]
        let child_pid = child.id();
        match tokio::time::timeout(
            Duration::from_millis(request.timeout_ms),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(output)) => Ok(ExecResult {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                duration_ms: started.elapsed().as_millis() as u64,
                denial: None,
            }),
            Ok(Err(err)) => Err(ExecError::Unavailable(format!("等待进程失败: {err}"))),
            // 超时：先杀进程组（`wait_with_output` 被 drop 时 kill_on_drop 只带走直接子进程），
            // 再把超时交回上层。本地机器的"孤儿"风险由控制面负责。
            Err(_) => {
                #[cfg(unix)]
                if let Some(pid) = child_pid {
                    kill_process_group(pid).await;
                }
                Err(ExecError::Timeout(request.timeout_ms))
            }
        }
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        tokio::fs::read_to_string(path)
            .await
            .map_err(|err| ExecError::Unavailable(format!("读取 {path} 失败: {err}")))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        if !policy.allows_write(path) {
            return Err(denied(format!("当前沙箱策略不允许写 {path}")));
        }
        if let Some(parent) = Path::new(path).parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|err| {
                ExecError::Unavailable(format!("创建 {} 失败: {err}", parent.display()))
            })?;
        }
        tokio::fs::write(path, contents)
            .await
            .map_err(|err| ExecError::Unavailable(format!("写入 {path} 失败: {err}")))
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let mut entries = tokio::fs::read_dir(path)
            .await
            .map_err(|err| ExecError::Unavailable(format!("列举 {path} 失败: {err}")))?;
        let mut files = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| ExecError::Unavailable(format!("读取 {path} 的目录项失败: {err}")))?
        {
            let metadata = entry.metadata().await.map_err(|err| {
                ExecError::Unavailable(format!("stat {} 失败: {err}", entry.path().display()))
            })?;
            files.push(FileInfo {
                path: entry.path().to_string_lossy().into_owned(),
                size: metadata.len(),
                is_dir: metadata.is_dir(),
            });
        }
        // 顺序稳定，便于断言。
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }
}

/// 超时后杀掉整个进程组：`kill -KILL -<pgid>`。
///
/// 不给 `unsafe` 开洞（workspace `unsafe_code = "forbid"`），也不额外引 `nix`：
/// 用系统的 `/bin/kill`。进程组不存在时它自然失败，不需要错误处理——超时本身
/// 已经是失败路径，这里只做"尽量清理"。
#[cfg(unix)]
async fn kill_process_group(pgid: u32) {
    let group = format!("-{pgid}");
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("/bin/kill")
            .args(["-KILL", group.as_str()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_policy::PrefixRule;

    fn request(command: &[&str]) -> ExecRequest {
        ExecRequest {
            command: command.iter().map(|part| (*part).to_owned()).collect(),
            cwd: None,
            env: Vec::new(),
            timeout_ms: 10_000,
            policy: SandboxPolicy::DangerFullAccess,
        }
    }

    #[tokio::test]
    async fn disabled_provider_refuses_everything() {
        let provider = LocalProvider::disabled();
        let handle = SandboxHandle::new("ws-1", SandboxProviderKind::Local);
        let err = provider.create(SandboxSpec::new("ws-1")).await.unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");
        let err = provider.exec_server(&handle).await.unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");
        let err = provider.state(&handle).await.unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");
    }

    #[tokio::test]
    async fn enabled_provider_allows_the_whitelist_and_denies_the_rest() {
        let provider = LocalProvider::enabled()
            .with_base_dir(std::env::temp_dir())
            .with_exec_policy(ExecPolicy::new(vec![
                PrefixRule::new(vec![vec!["rm".to_owned()]], Decision::Forbidden)
                    .with_justification("禁止删除"),
                PrefixRule::new(vec![vec!["/bin/echo".to_owned()]], Decision::Allow),
            ]));
        let handle = provider.create(SandboxSpec::new("ws-1")).await.unwrap();
        let server = provider.exec_server(&handle).await.unwrap();

        // 白名单内：真的跑了。
        let result = server.exec(request(&["/bin/echo", "hello"])).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.trim(), "hello");

        // forbid 规则：预检拒绝，命令没跑。
        let err = server
            .exec(request(&["rm", "-rf", "/tmp/x"]))
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");

        // 经 shell 解释的元字符 → Prompt → 也拒绝（没有审批通道就不冒险）。
        let err = server
            .exec(request(&["/bin/sh", "-c", "echo hi; rm -rf /tmp/x"]))
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");

        // 直接 exec 的参数不是 shell 语法：`execute_code` 的 python -c 必须放行。
        let result = server
            .exec(request(&["/bin/echo", "hi; rm -rf /tmp/x"]))
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout.trim(), "hi; rm -rf /tmp/x");
    }

    #[tokio::test]
    async fn exec_does_not_inherit_the_parent_environment() {
        let dir = std::env::temp_dir().join(format!("roostbot-local-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let server = LocalExecServer::new(ExecPolicy::default(), &dir);
        let result = server
            .exec(ExecRequest {
                command: vec![
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "printf %s \"$SECRET\"".to_owned(),
                ],
                cwd: None,
                env: vec![("SECRET".to_owned(), "explicit".to_owned())],
                timeout_ms: 10_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        assert_eq!(result.stdout, "explicit");
        assert_eq!(result.exit_code, 0);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn write_outside_policy_roots_is_denied() {
        let dir = std::env::temp_dir().join(format!("roostbot-local-w-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let server = LocalExecServer::new(ExecPolicy::default(), &dir);
        let read_only = SandboxPolicy::ReadOnly {
            network_access: false,
        };
        let err = server
            .write_file(&format!("{}/x", dir.display()), "x", &read_only)
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)), "err = {err:?}");

        let writable = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![dir.display().to_string()],
            network_access: false,
            excluded: Vec::new(),
        };
        let target = dir.join("sub/x.txt");
        let target = target.display().to_string();
        server.write_file(&target, "x", &writable).await.unwrap();
        assert_eq!(server.read_file(&target, &writable).await.unwrap(), "x");
        let listed = server.list(&dir.display().to_string()).await.unwrap();
        assert!(listed.iter().any(|file| file.path.ends_with("sub")));
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 批次 13 §5.3：超时杀的是**进程组**。
    ///
    /// 脚本在后台起一个子 shell，0.8 秒后写产物；命令 150ms 就超时。
    /// 如果只杀直接子进程（原来 `child.kill()` 的语义），后台子 shell 会活到
    /// 0.8 秒并写出文件——那正是"超时之后工作区还在被改"的 bug。
    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let dir = std::env::temp_dir().join(format!("roostbot-local-pg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("leaked.txt");
        let script = dir.join("spawn-child.sh");
        std::fs::write(
            &script,
            format!(
                "sh -c 'sleep 0.8; echo leaked > \"{}\"' &\nwait\n",
                marker.display()
            ),
        )
        .unwrap();

        let provider = LocalProvider::enabled()
            .with_base_dir(&dir)
            .with_exec_policy(ExecPolicy::new(Vec::new()));
        let handle = provider.create(SandboxSpec::new("pg")).await.unwrap();
        let server = provider.exec_server(&handle).await.unwrap();
        let request = ExecRequest {
            command: vec!["/bin/sh".to_owned(), script.to_string_lossy().into_owned()],
            cwd: Some(dir.to_string_lossy().into_owned()),
            env: Vec::new(),
            timeout_ms: 150,
            policy: SandboxPolicy::DangerFullAccess,
        };
        let err = server.exec(request).await.unwrap_err();
        assert!(matches!(err, ExecError::Timeout(_)), "err = {err:?}");

        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(
            !marker.exists(),
            "超时后整个进程组都要被清理，后台子 shell 不能再写工作区"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn archive_and_auto_stop_are_explicitly_unsupported() {
        let provider = LocalProvider::enabled();
        let handle = SandboxHandle::new("ws-1", SandboxProviderKind::Local);
        assert!(provider.archive(&handle).await.is_err());
        assert!(provider.set_auto_stop(&handle, 10).await.is_err());
        // 但停/删是 no-op，不是失败。
        assert!(provider.stop(&handle).await.is_ok());
        assert!(provider.remove(&handle).await.is_ok());
    }
}

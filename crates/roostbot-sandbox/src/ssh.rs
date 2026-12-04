//! SSH / 自有机器 provider（issue #76 最小闭环）。
//!
//! 不抄 pi 的 4.4k 行守护进程：这里直接用 OpenSSH 客户端在远端跑 shell，语义与
//! docker provider 对齐（create 幂等、exec、read/write/list、失败分类）。区别：
//!
//! - **机器是用户自己的**：`stop` / `archive` / `remove` 一律返回明确错误，
//!   绝不断开或删除用户的机器（控制面据此回 501 / 忽略）。
//! - **不做文件同步**：`create` 只在远端 `mkdir -p` 工作区；宿主已有文件不会自动
//!   上传（见 `docs/design/sandbox-providers.md` §12）。远端路径由 `mounts[0].0`
//!   的目录名映射到 `ROOSTBOT_SSH_ROOT/<dir>`。
//! - **host key 校验**：默认 `StrictHostKeyChecking=accept-new` + `BatchMode=yes`，
//!   known_hosts 可配置；只有显式 `ROOSTBOT_SSH_INSECURE=1` 才关闭校验（测试用）。
//!
//! 配置（`SandboxSettings::from_env`）：
//!
//! ```text
//! ROOSTBOT_SSH_HOST=example.com
//! ROOSTBOT_SSH_PORT=22
//! ROOSTBOT_SSH_USER=alice
//! ROOSTBOT_SSH_KEY_PATH=~/.ssh/id_ed25519
//! ROOSTBOT_SSH_KNOWN_HOSTS=~/.ssh/known_hosts
//! ROOSTBOT_SSH_ROOT=/home/alice/roostbot-workspaces
//! ```

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
    map_workspace_path, sandbox_join,
};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

/// SSH 连接配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// 私钥路径；`None` = 用 ssh-agent / 默认密钥。
    pub key_path: Option<PathBuf>,
    /// known_hosts 文件；`None` = OpenSSH 默认。
    pub known_hosts: Option<PathBuf>,
    /// 远端工作区根（默认 `/home/<user>/roostbot-workspaces`）。
    pub root: String,
    /// 仅测试：关闭 host key 校验（`StrictHostKeyChecking=no`）。
    pub insecure: bool,
}

impl Default for SshSettings {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            user: String::new(),
            key_path: None,
            known_hosts: None,
            root: "/tmp/roostbot-workspaces".to_owned(),
            insecure: false,
        }
    }
}

impl SshSettings {
    /// 至少配了 host 才算一个可用的 SSH 执行面。
    #[must_use]
    pub fn configured(&self) -> bool {
        !self.host.trim().is_empty()
    }

    /// 默认远端根：有 user 时用 `~` 展开后的绝对路径，否则 `/tmp`。
    #[must_use]
    pub fn default_root(user: &str) -> String {
        if user.trim().is_empty() {
            "/tmp/roostbot-workspaces".to_owned()
        } else {
            format!("/home/{}/roostbot-workspaces", user.trim())
        }
    }

    /// 从环境变量读（空白视为未配置）。
    #[must_use]
    pub fn from_env() -> Self {
        let host = std::env::var("ROOSTBOT_SSH_HOST")
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        let user = std::env::var("ROOSTBOT_SSH_USER")
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        let port = std::env::var("ROOSTBOT_SSH_PORT")
            .ok()
            .and_then(|raw| raw.trim().parse::<u16>().ok())
            .filter(|port| *port > 0)
            .unwrap_or(22);
        let key_path = std::env::var("ROOSTBOT_SSH_KEY_PATH")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let known_hosts = std::env::var("ROOSTBOT_SSH_KNOWN_HOSTS")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let root = std::env::var("ROOSTBOT_SSH_ROOT")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| Self::default_root(&user));
        let insecure = matches!(
            std::env::var("ROOSTBOT_SSH_INSECURE")
                .ok()
                .map(|value| value.trim().to_ascii_lowercase())
                .as_deref(),
            Some("1" | "true" | "yes")
        );
        Self {
            host,
            port,
            user,
            key_path,
            known_hosts,
            root,
            insecure,
        }
    }
}

/// POSIX shell 单引号引用：`it's` → `'it'"'"'s'`。
#[must_use]
pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

/// 构造 OpenSSH 参数（不含 `ssh` 本体）。纯函数，便于测试安全默认值。
#[must_use]
pub fn ssh_args(settings: &SshSettings, remote_command: &str) -> Vec<String> {
    let mut args = vec![
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=15".to_owned(),
        "-p".to_owned(),
        settings.port.to_string(),
    ];
    if settings.insecure {
        args.push("-o".to_owned());
        args.push("StrictHostKeyChecking=no".to_owned());
        args.push("-o".to_owned());
        args.push("UserKnownHostsFile=/dev/null".to_owned());
    } else {
        args.push("-o".to_owned());
        args.push("StrictHostKeyChecking=accept-new".to_owned());
        if let Some(known_hosts) = &settings.known_hosts {
            args.push("-o".to_owned());
            args.push(format!("UserKnownHostsFile={}", known_hosts.display()));
        }
    }
    if let Some(key_path) = &settings.key_path {
        args.push("-i".to_owned());
        args.push(key_path.display().to_string());
    }
    let user = settings.user.trim();
    let host = settings.host.trim();
    if user.is_empty() {
        args.push(host.to_owned());
    } else {
        args.push(format!("{user}@{host}"));
    }
    args.push(remote_command.to_owned());
    args
}

/// 远端命令串：cwd + env + argv，全部逐项引用（不做字符串拼接注入）。
#[must_use]
pub fn remote_command(request: &ExecRequest) -> String {
    let argv = request
        .command
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let body = if request.env.is_empty() {
        argv
    } else {
        let envs = request
            .env
            .iter()
            .map(|(key, value)| format!("{}={}", shell_quote(key), shell_quote(value)))
            .collect::<Vec<_>>()
            .join(" ");
        format!("env {envs} {argv}")
    };
    match request.cwd.as_deref() {
        Some(cwd) if !cwd.trim().is_empty() => format!("cd {} && {body}", shell_quote(cwd)),
        _ => body,
    }
}

/// 工作区映射：宿主根 → 远端根。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteMapping {
    host_root: PathBuf,
    remote_root: String,
}

/// SSH provider。`binary` 可替换成测试脚本。
#[derive(Debug, Clone)]
pub struct SshProvider {
    settings: SshSettings,
    binary: String,
    mappings: Arc<Mutex<Vec<RemoteMapping>>>,
}

impl SshProvider {
    #[must_use]
    pub fn new(settings: SshSettings) -> Self {
        Self {
            settings,
            binary: "ssh".to_owned(),
            mappings: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 测试用：替换 `ssh` 可执行文件（脚本）,不碰真实网络。
    #[must_use]
    pub fn with_binary(mut self, binary: impl Into<String>) -> Self {
        self.binary = binary.into();
        self
    }

    fn ensure_configured(&self) -> Result<(), ExecError> {
        if self.settings.configured() {
            Ok(())
        } else {
            Err(ExecError::Unavailable(
                "ssh provider 未配置（设置 ROOSTBOT_SSH_HOST）".to_owned(),
            ))
        }
    }

    async fn run_remote(&self, remote: &str) -> Result<(i32, String, String), ExecError> {
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(ssh_args(&self.settings, remote))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = command
            .output()
            .await
            .map_err(|err| ssh_spawn_error(&err))?;
        let code = output.status.code().unwrap_or(-1);
        if code == 255 {
            return Err(ExecError::Sandbox {
                kind: SandboxFailureKind::HostUnavailable,
                message: format!(
                    "ssh 连接失败（host={}）: {}",
                    self.settings.host,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            });
        }
        Ok((
            code,
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    fn remember(&self, host_root: Option<&Path>, remote_root: &str) {
        let Some(host_root) = host_root else {
            return;
        };
        if let Ok(mut mappings) = self.mappings.lock() {
            if let Some(existing) = mappings
                .iter_mut()
                .find(|mapping| mapping.host_root == host_root)
            {
                remote_root.clone_into(&mut existing.remote_root);
            } else {
                mappings.push(RemoteMapping {
                    host_root: host_root.to_path_buf(),
                    remote_root: remote_root.to_owned(),
                });
            }
        }
    }
}

fn ssh_spawn_error(err: &std::io::Error) -> ExecError {
    ExecError::Unavailable(format!("无法启动 ssh: {err}"))
}

fn remote_error(code: i32, stderr: &str, context: &str) -> ExecError {
    ExecError::Sandbox {
        kind: SandboxFailureKind::Fatal,
        message: format!("{context} 失败（exit {code}）: {}", stderr.trim()),
    }
}

/// 目录名：只留安全字符，避免远端路径穿越。
fn dir_name(workspace_id: &str) -> String {
    let cleaned: String = workspace_id
        .chars()
        .take(64)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "workspace".to_owned()
    } else {
        cleaned
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or(".", |(parent, _)| parent)
}

#[async_trait::async_trait]
impl SandboxProvider for SshProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Ssh
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(workspace_id, SandboxProviderKind::Ssh)
    }

    fn map_path(&self, host: &Path) -> Option<String> {
        let mappings = self.mappings.lock().ok()?;
        let mapping = mappings
            .iter()
            .filter(|mapping| host.starts_with(&mapping.host_root))
            .max_by_key(|mapping| mapping.host_root.components().count())?;
        map_workspace_path(&mapping.host_root, &mapping.remote_root, host)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        self.ensure_configured()?;
        let host_root = spec.mounts.first().map(|(host, _)| PathBuf::from(host));
        let remote_root = match &host_root {
            Some(host_root) => {
                let name = host_root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map_or_else(|| dir_name(&spec.workspace_id), dir_name);
                sandbox_join(&self.settings.root, &name)
            }
            None => sandbox_join(&self.settings.root, &dir_name(&spec.workspace_id)),
        };
        let (code, _, stderr) = self
            .run_remote(&format!("mkdir -p -- {}", shell_quote(&remote_root)))
            .await?;
        if code != 0 {
            return Err(remote_error(code, &stderr, "创建远端工作区"));
        }
        self.remember(host_root.as_deref(), &remote_root);
        Ok(SandboxHandle::new(
            spec.workspace_id,
            SandboxProviderKind::Ssh,
        ))
    }

    async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        self.ensure_configured()?;
        match self.run_remote("true").await {
            Ok((0, _, _)) => Ok(SandboxState::Ready),
            Ok((code, _, stderr)) => Err(remote_error(code, &stderr, "探测远端")),
            Err(err) => Err(err),
        }
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Unavailable(
            "ssh provider 不会停止用户自己的机器（能力不支持）".to_owned(),
        ))
    }

    async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Unavailable(
            "ssh provider 没有归档能力（机器归用户所有）".to_owned(),
        ))
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Err(ExecError::Unavailable(
            "ssh provider 不会删除用户自己的机器（能力不支持）".to_owned(),
        ))
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Fatal,
            message: "ssh provider 不支持自动停机（机器归用户所有）".to_owned(),
        })
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(serde_json::json!({
            "kind": "ssh",
            "host": self.settings.host,
            "port": self.settings.port,
            "user": self.settings.user,
            "root": self.settings.root,
            "file_sync": "none",
        }))
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        classify_exec_error(err)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        self.ensure_configured()?;
        Ok(Arc::new(SshExecServer {
            settings: self.settings.clone(),
            binary: self.binary.clone(),
            mappings: Arc::clone(&self.mappings),
        }))
    }
}

/// 远端执行器。与 [`SshProvider`] 共用配置和路径映射。
#[derive(Debug, Clone)]
pub struct SshExecServer {
    settings: SshSettings,
    binary: String,
    mappings: Arc<Mutex<Vec<RemoteMapping>>>,
}

/// 文件操作的单次 ssh 墙钟（exec 用请求自己的 timeout）。
const FILE_TIMEOUT: Duration = Duration::from_secs(120);

impl SshExecServer {
    fn command(&self, remote: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(ssh_args(&self.settings, remote))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    async fn run(
        &self,
        remote: &str,
        timeout: Duration,
    ) -> Result<(i32, String, String), ExecError> {
        let child = self
            .command(remote)
            .spawn()
            .map_err(|err| ssh_spawn_error(&err))?;
        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(result) => result.map_err(|err| ssh_spawn_error(&err))?,
            Err(_) => {
                // `wait_with_output` 的 future 持有 Child；drop 时 kill_on_drop 收掉 ssh。
                return Err(ExecError::Timeout(timeout.as_millis() as u64));
            }
        };
        let code = output.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if code == 255 {
            return Err(ExecError::Sandbox {
                kind: SandboxFailureKind::HostUnavailable,
                message: format!("ssh 连接失败: {}", stderr.trim()),
            });
        }
        Ok((code, stdout, stderr))
    }
}

#[async_trait::async_trait]
impl ExecServer for SshExecServer {
    fn map_path(&self, host: &Path) -> Option<String> {
        let mappings = self.mappings.lock().ok()?;
        let mapping = mappings
            .iter()
            .filter(|mapping| host.starts_with(&mapping.host_root))
            .max_by_key(|mapping| mapping.host_root.components().count())?;
        map_workspace_path(&mapping.host_root, &mapping.remote_root, host)
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let started = std::time::Instant::now();
        let remote = remote_command(&request);
        let timeout = Duration::from_millis(request.timeout_ms.max(1));
        let (code, stdout, stderr) = self.run(&remote, timeout).await?;
        Ok(ExecResult {
            exit_code: code,
            stdout,
            stderr,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        let (code, stdout, stderr) = self
            .run(&format!("cat -- {}", shell_quote(path)), FILE_TIMEOUT)
            .await?;
        if code != 0 {
            return Err(remote_error(code, &stderr, "读取远端文件"));
        }
        Ok(stdout)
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
        let remote = format!(
            "mkdir -p -- {} && cat > {}",
            shell_quote(parent_dir(path)),
            shell_quote(path)
        );
        let mut child = self
            .command(&remote)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|err| ssh_spawn_error(&err))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(contents.as_bytes())
                .await
                .map_err(|err| ExecError::Unavailable(format!("写 ssh stdin 失败: {err}")))?;
            drop(stdin);
        }
        let output = tokio::time::timeout(FILE_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_| ExecError::Timeout(FILE_TIMEOUT.as_millis() as u64))?
            .map_err(|err| ssh_spawn_error(&err))?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 {
            return Err(remote_error(
                code,
                &String::from_utf8_lossy(&output.stderr),
                "写入远端文件",
            ));
        }
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        // GNU find（roostbot-sandbox 与主流发行版都有；BusyBox 支不支持在文档里写明）。
        let remote = format!(
            "find {} -mindepth 1 -maxdepth 1 -printf '%y\\t%s\\t%p\\n'",
            shell_quote(path)
        );
        let (code, stdout, stderr) = self.run(&remote, FILE_TIMEOUT).await?;
        if code != 0 {
            return Err(remote_error(code, &stderr, "列远端目录"));
        }
        let mut files = Vec::new();
        for line in stdout.lines() {
            let mut parts = line.splitn(3, '\t');
            let Some(kind) = parts.next() else { continue };
            let Some(size) = parts.next().and_then(|raw| raw.parse::<u64>().ok()) else {
                continue;
            };
            let Some(name) = parts.next() else { continue };
            files.push(FileInfo {
                path: name.to_owned(),
                size,
                is_dir: kind == "d",
            });
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn settings() -> SshSettings {
        SshSettings {
            host: "example.com".to_owned(),
            port: 2222,
            user: "alice".to_owned(),
            key_path: Some(PathBuf::from("/keys/id")),
            known_hosts: Some(PathBuf::from("/known_hosts")),
            root: "/home/alice/ws".to_owned(),
            insecure: false,
        }
    }

    #[test]
    fn ssh_args_verify_host_keys_by_default() {
        let args = ssh_args(&settings(), "true");
        assert!(args.contains(&"BatchMode=yes".to_owned()));
        assert!(args.contains(&"StrictHostKeyChecking=accept-new".to_owned()));
        assert!(args.contains(&"UserKnownHostsFile=/known_hosts".to_owned()));
        assert!(args.contains(&"-p".to_owned()));
        assert!(args.contains(&"2222".to_owned()));
        assert!(args.contains(&"alice@example.com".to_owned()));
        assert_eq!(args.last().map(String::as_str), Some("true"));
        assert!(!args.iter().any(|arg| arg == "StrictHostKeyChecking=no"));

        let mut insecure = settings();
        insecure.insecure = true;
        let args = ssh_args(&insecure, "true");
        assert!(args.contains(&"StrictHostKeyChecking=no".to_owned()));
        assert!(args.contains(&"UserKnownHostsFile=/dev/null".to_owned()));
    }

    #[test]
    fn remote_command_quotes_argv_env_and_cwd() {
        let request = ExecRequest {
            command: vec!["printf".to_owned(), "a b'c".to_owned()],
            cwd: Some("/home/ws dir".to_owned()),
            env: vec![("K".to_owned(), "v v".to_owned())],
            timeout_ms: 1000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        let remote = remote_command(&request);
        assert!(remote.starts_with("cd '/home/ws dir' && env 'K'='v v'"));
        assert!(
            remote.contains("'printf' 'a b'\"'\"'c'"),
            "remote = {remote}"
        );
    }

    #[test]
    fn workspace_names_and_parent_are_sanitized() {
        assert_eq!(dir_name("ws/../../etc"), "ws_.._.._etc");
        assert_eq!(dir_name(""), "workspace");
        assert_eq!(parent_dir("/a/b/c"), "/a/b");
        assert_eq!(parent_dir("relative"), ".");
    }

    /// 用假 `ssh` 脚本跑 create/state/exec/read/write/list，不碰网络。
    #[tokio::test]
    async fn provider_round_trips_through_a_fake_ssh_binary() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("ssh.log");
        let script = dir.path().join("fake-ssh");
        let body = format!(
            r#"#!/bin/sh
cmd=""
for last; do :; done
cmd="$last"
printf '%s\n' "$cmd" >> "{log}"
case "$cmd" in
  # 写文件是 `mkdir -p && cat > path`：必须先吃掉 stdin，否则父进程写管道时
  # 子进程已 exit 0 → EPIPE（Linux CI 上稳定复现）。
  *"cat >"*) cat >/dev/null; exit 0 ;;
  *"mkdir -p"*) exit 0 ;;
  *"true"*) exit 0 ;;
  *"cat --"*) printf 'file-body\n'; exit 0 ;;
  *"find "*)
    printf 'f\t5\t/remote/root/a.txt\n'; printf 'd\t0\t/remote/root/sub\n'; exit 0 ;;
  *"'printf' 'hello'"*) printf 'hello\n'; exit 0 ;;
  *"exit 3"*) exit 3 ;;
  *) printf 'unexpected: %s\n' "$cmd" >&2; exit 64 ;;
esac
"#,
            log = log.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut settings = settings();
        settings.insecure = true;
        let provider = SshProvider::new(settings).with_binary(script.display().to_string());
        let mut spec = SandboxSpec::new("ws-1");
        spec.mounts = vec![("/host/ws".to_owned(), "/ignored".to_owned())];
        let handle = provider.create(spec).await.unwrap();
        assert_eq!(handle.provider, SandboxProviderKind::Ssh);
        assert_eq!(provider.state(&handle).await.unwrap(), SandboxState::Ready);

        let exec = provider.exec_server(&handle).await.unwrap();
        assert_eq!(
            exec.map_path(Path::new("/host/ws/sub/a.txt")).as_deref(),
            Some("/home/alice/ws/ws/sub/a.txt")
        );
        let request = ExecRequest {
            command: vec!["printf".to_owned(), "hello".to_owned()],
            cwd: None,
            env: Vec::new(),
            timeout_ms: 5_000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        let result = exec.exec(request).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hello\n");

        let failing = ExecRequest {
            command: vec!["sh".to_owned(), "-c".to_owned(), "exit 3".to_owned()],
            cwd: None,
            env: Vec::new(),
            timeout_ms: 5_000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        assert_eq!(exec.exec(failing).await.unwrap().exit_code, 3);

        assert_eq!(
            exec.read_file("/remote/root/a.txt", &SandboxPolicy::DangerFullAccess)
                .await
                .unwrap(),
            "file-body\n"
        );
        exec.write_file(
            "/remote/root/new.txt",
            "x",
            &SandboxPolicy::DangerFullAccess,
        )
        .await
        .unwrap();
        let listed = exec.list("/remote/root").await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].path, "/remote/root/a.txt");
        assert!(listed[1].is_dir);

        // 生命周期能力必须明确拒绝，不假装成功。
        assert!(matches!(
            provider.stop(&handle).await,
            Err(ExecError::Unavailable(_))
        ));
        assert!(provider.archive(&handle).await.is_err());
        assert!(provider.remove(&handle).await.is_err());

        let log = std::fs::read_to_string(log).unwrap();
        assert!(
            log.contains("mkdir -p -- '/home/alice/ws/ws'"),
            "log = {log}"
        );
    }
}

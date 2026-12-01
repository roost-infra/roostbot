//! 执行服务（骨架）。
//!
//! Codex 把"执行"做成独立进程的 RPC（`exec-server`，走 unix socket），
//! 主进程只发请求、收结果。这样同一个 agent 可以跑本地、跑容器、跑远端机器。
//!
//! 我们这里只钉 **trait 与数据结构**：
//! - `ExecServer`：执行命令、读写文件；
//! - `LocalExecServer`：骨架实现，一律返回 `Unavailable`（**故意不执行任何东西**）。
//!
//! 真正实现时有两个后端：本机进程（开发）与沙箱（生产）。
//!
//! 两层：
//! - [`ExecServer`]：**机器内**怎么执行（exec / 读写文件）。工具层只依赖它。
//! - [`SandboxProvider`]：**机器本身**的生命周期（create / state / stop / archive /
//!   remove / classify）。控制面只依赖它。
//!
//! 拆两层的理由见 [`sandbox`] 模块文档与 `docs/design/sandbox-providers.md`。

use std::path::Path;

use roostbot_policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod sandbox;

pub use sandbox::{
    EnvProvider, EnvUpdate, FileTransferProvider, MetricsProvider, PreviewProvider, PreviewUrl,
    RecoveryProvider, SandboxFailureKind, SandboxHandle, SandboxMetrics, SandboxProvider,
    SandboxProviderKind, SandboxSpec, SandboxState, SessionCommand, SessionLogs, SessionProvider,
    classify_exec_error, map_workspace_path, sandbox_join,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    pub command: Vec<String>,
    pub cwd: Option<String>,
    /// 显式传入的环境变量（不继承父进程环境）。
    pub env: Vec<(String, String)>,
    /// 超时毫秒。
    pub timeout_ms: u64,
    /// 本次执行适用的沙箱策略。
    pub policy: SandboxPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    /// 若本次执行被沙箱/策略拒绝，这里给出结构化原因；正常结束为 `None`。
    ///
    /// 「执行了但被拒绝」不是 `ExecError`：命令确实跑起来了，只是动作被拦下，
    /// 上层应据此走 `roostbot_policy::classify` 的升级审批路径。
    #[serde(default)]
    pub denial: Option<roostbot_policy::Denial>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Error)]
pub enum ExecError {
    /// **预检**拒绝：命令连尝试执行都没有发生（例如 cwd 在只读策略之外）。
    /// 执行后才发现被沙箱拒绝，属于 [`ExecResult::denial`]，不是错误。
    #[error("被策略拒绝: {0}")]
    Denied(String),
    #[error("执行后端不可用: {0}")]
    Unavailable(String),
    #[error("执行超时（{0} ms）")]
    Timeout(u64),
    #[error("路径越界: {0}")]
    PathEscapes(String),
    /// 沙箱层的失败，**带结构化的分类**。
    ///
    /// 为什么不复用 `Unavailable(String)`：机器生死不能靠文案判断
    /// （`docs/design/sandbox-providers.md` §4）。provider 在构造错误时就知道
    /// 是 404 还是 503，把它写进 `kind`，比让上层 `contains("not found")` 可靠。
    /// 这是新增变体，旧变体的语义与报文都没动。
    #[error("沙箱失败({kind:?}): {message}")]
    Sandbox {
        kind: sandbox::SandboxFailureKind,
        message: String,
    },
}

/// 执行后端。实现可以是本机、容器、或远端的 exec-server。
#[async_trait::async_trait]
pub trait ExecServer: Send + Sync + std::fmt::Debug {
    /// 宿主路径 → 这个执行器看到的路径。
    ///
    /// 默认 `None` = **不做映射**：宿主路径原样交给后端（local / docker 的语义，
    /// 容器靠 bind mount 让同一个路径可用）。远端 provider（daytona）覆盖它，
    /// 把宿主工作区根映射到沙箱内的路径；映射不了时仍返回 `None`，由调用方决定
    /// 拒绝还是告警（见 `roostbot-sandbox` 的 daytona 实现）。
    fn map_path(&self, _host: &Path) -> Option<String> {
        None
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError>;

    async fn read_file(&self, path: &str, policy: &SandboxPolicy) -> Result<String, ExecError>;

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError>;

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError>;
}

/// 骨架实现：**不执行任何命令**，只校验策略然后返回不可用。
///
/// 这样上层可以先接上 wiring、写测试，而不会因为"忘了关开关"真的跑命令。
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalExecServer;

#[async_trait::async_trait]
impl ExecServer for LocalExecServer {
    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        if !request
            .policy
            .allows_write(request.cwd.as_deref().unwrap_or("."))
        {
            return Err(ExecError::Denied(
                "当前沙箱策略不允许在该目录执行".to_owned(),
            ));
        }
        Err(ExecError::Unavailable(
            "LocalExecServer 是骨架，未实现命令执行".to_owned(),
        ))
    }

    async fn read_file(&self, _path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Err(ExecError::Unavailable("未实现文件读取".to_owned()))
    }

    async fn write_file(
        &self,
        _path: &str,
        _contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        if !policy.allows_write(_path) {
            return Err(ExecError::Denied(format!("策略不允许写 {_path}")));
        }
        Err(ExecError::Unavailable("未实现文件写入".to_owned()))
    }

    async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
        Err(ExecError::Unavailable("未实现目录列举".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(policy: SandboxPolicy, cwd: &str) -> ExecRequest {
        ExecRequest {
            command: vec!["ls".to_owned()],
            cwd: Some(cwd.to_owned()),
            env: Vec::new(),
            timeout_ms: 1_000,
            policy,
        }
    }

    #[tokio::test]
    async fn skeleton_refuses_to_execute_but_respects_policy() {
        let read_only = SandboxPolicy::ReadOnly {
            network_access: false,
        };
        let err = LocalExecServer
            .exec(request(read_only, "/repo"))
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)));

        let full = SandboxPolicy::DangerFullAccess;
        let err = LocalExecServer
            .exec(request(full, "/repo"))
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Unavailable(_)));
    }

    #[tokio::test]
    async fn write_outside_roots_is_denied_before_backend() {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec!["/repo".to_owned()],
            network_access: false,
            excluded: Vec::new(),
        };
        let err = LocalExecServer
            .write_file("/etc/passwd", "x", &policy)
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::Denied(_)));
    }

    #[test]
    fn result_can_carry_a_sandbox_denial_and_serializes() {
        let result = ExecResult {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Operation not permitted".to_owned(),
            duration_ms: 7,
            denial: Some(
                roostbot_policy::Denial::new(
                    roostbot_policy::DenialKind::SandboxWriteDenied,
                    "/etc/passwd",
                )
                .with_argv(vec!["tee".to_owned(), "/etc/passwd".to_owned()]),
            ),
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"sandbox_write_denied\""), "json = {json}");
        assert!(json.contains("\"denial\""), "json = {json}");
        let parsed: ExecResult = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, result);

        // 正常结束：denial 为 None，旧报文反序列化也仍然成立。
        let ok = ExecResult {
            exit_code: 0,
            stdout: "ok".to_owned(),
            stderr: String::new(),
            duration_ms: 1,
            denial: None,
        };
        let json = serde_json::to_string(&ok).unwrap();
        assert!(json.contains("\"denial\":null"), "json = {json}");
        assert_eq!(serde_json::from_str::<ExecResult>(&json).unwrap(), ok);

        let legacy: ExecResult =
            serde_json::from_str(r#"{"exit_code":0,"stdout":"","stderr":"","duration_ms":3}"#)
                .unwrap();
        assert_eq!(legacy.denial, None);
    }
}

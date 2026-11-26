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

use roostbot_policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("被策略拒绝: {0}")]
    Denied(String),
    #[error("执行后端不可用: {0}")]
    Unavailable(String),
    #[error("执行超时（{0} ms）")]
    Timeout(u64),
    #[error("路径越界: {0}")]
    PathEscapes(String),
}

/// 执行后端。实现可以是本机、容器、或远端的 exec-server。
#[async_trait::async_trait]
pub trait ExecServer: Send + Sync + std::fmt::Debug {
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
}

//! 执行后端（**D 面**）：本机 / 容器 / 远端的执行实现。
//!
//! 契约（`ExecServer` / `SandboxProvider` 与它们的值类型）已上提到 `roostbot-ports`（K 面）：
//! 控制面依赖端口，不依赖实现。这里只留**实现**，并 `pub use` 回端口，
//! 让既有 `roostbot_exec::ExecServer` 的写法继续可用（不改调用点）。
//!
//! 实现：`LocalExecServer`（骨架，一律 `Unavailable`，**故意不执行任何东西**）。

use roostbot_policy::SandboxPolicy;

// 契约从端口转出：既有调用点不用改（含 `roostbot_exec::sandbox::…` 这种路径写法）。
pub use roostbot_ports::sandbox;
pub use roostbot_ports::sandbox::*;
pub use roostbot_ports::{ExecError, ExecRequest, ExecResult, ExecServer, FileInfo};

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

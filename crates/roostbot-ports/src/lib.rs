//! 端口（**K 面**）：数据面能力的 trait 与值类型。
//!
//! # 为什么需要这个 crate
//!
//! 控制面（`roostbot-api`）要持有 `Arc<dyn ExecServer>` / `Arc<dyn SandboxProvider>`，
//! 但它**不该因此依赖数据面的实现 crate**。trait 与值类型放在实现方所在的 crate 里，
//! 就等于把"谁能实现"和"谁能调用"绑死了：换一个执行后端要改控制面的 Cargo.toml。
//!
//! 这里只放**契约**：没有任何实现、没有 IO、没有 tokio runtime 依赖
//! （`#[async_trait]` 只是把 `async fn` 变成可 dyn 的形状）。
//!
//! # 两层接口，故意不合并
//!
//! - [`ExecServer`]：**机器内**怎么执行（exec / 读写文件 / 列目录）。工具层只依赖它。
//! - [`sandbox::SandboxProvider`]：**机器本身**的生命周期（create / state / stop /
//!   archive / remove / classify）。控制面只依赖它。
//!
//! 合并成一个接口会让每个新 provider 都被迫实现它根本不支持的能力，见
//! `docs/design/sandbox-providers.md`。
//!
//! # 边界
//!
//! 依赖只有 `roostbot-policy`（[`SandboxPolicy`] / [`roostbot_policy::Denial`]）——
//! 同为 K 面，且 K 内部只允许 `core → protocol → policy → {ports, api-core}`。

use std::path::Path;

use roostbot_policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod desktop;
pub mod market;
pub mod sandbox;
pub mod sec;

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

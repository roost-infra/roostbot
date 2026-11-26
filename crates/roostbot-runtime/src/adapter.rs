//! Layer 4：AgentAdapter —— 容器里的 harness。
//!
//! 契约直接对齐 `roost-cloud` 的 `packages/agent-runtime`：
//! `probe` / `capabilities` / `openSession`，session 上 `send` / `cancel` / `close`。
//!
//! 与 roost-cloud 的差异只有一处：它用 `AsyncIterable<AgentEvent>`，
//! 我们用 `RuntimeSink` 回调 —— Rust 里回调比流对象更好接 axum / 通道。

use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::event::AgentEventRecord;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 支持哪些 harness。`Other` 留给未内置的 ACP 实现。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRuntimeKind {
    /// 平台自带 loop（在本进程内跑，不 spawn 子进程）。
    Native,
    Dsh,
    ClaudeCode,
    Codex,
    GrokBuild,
    Hermes,
    Other(String),
}

impl AgentRuntimeKind {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Native => "native",
            Self::Dsh => "dsh",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::GrokBuild => "grok-build",
            Self::Hermes => "hermes",
            Self::Other(name) => name,
        }
    }
}

/// harness 说哪种协议。ACP 是三家共用；Codex 有自己的 app-server。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeProtocol {
    /// Agent Client Protocol（DSH / Claude Code / Grok Build / Hermes）。
    Acp,
    /// Codex 自己的 JSON-RPC app-server。
    CodexAppServer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentProbe {
    pub ok: bool,
    pub version: Option<String>,
    pub binary: Option<String>,
    /// 是否看起来已登录、有可用模型。
    pub auth: AuthState,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Ok,
    Missing,
    Unknown,
}

/// 能力探测结果。UI 据此决定"能不能开审批卡片""能不能 resume"。
///
/// 这些 bool 是**线上契约的形状**（对齐 roost-cloud 的 `AgentCapabilities`），
/// 改成枚举会让前后端序列化对不上，所以允许这里出现多个 bool。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub streaming: bool,
    pub tools: ToolCapability,
    pub permissions: PermissionCapability,
    pub images_input: bool,
    pub images_output: bool,
    pub resume: bool,
    pub subagents: bool,
    pub mcp: bool,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    Native,
    Platform,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionCapability {
    Native,
    Bridge,
    None,
}

/// 各 harness 的默认能力（对齐 roost-cloud 的 `defaultCapabilities`）。
#[must_use]
pub fn default_capabilities(kind: &AgentRuntimeKind) -> AgentCapabilities {
    // 自带 loop 全能力；外部 harness 按各自实测。
    if kind == &AgentRuntimeKind::Native {
        return AgentCapabilities {
            streaming: true,
            tools: ToolCapability::Native,
            permissions: PermissionCapability::Bridge,
            images_input: true,
            images_output: false,
            resume: true,
            subagents: true,
            mcp: true,
            models: Vec::new(),
        };
    }

    let streaming = matches!(
        kind,
        AgentRuntimeKind::Dsh | AgentRuntimeKind::GrokBuild | AgentRuntimeKind::Hermes
    );
    let permissions = if kind == &AgentRuntimeKind::GrokBuild {
        PermissionCapability::Native
    } else {
        PermissionCapability::Bridge
    };
    let resume = kind == &AgentRuntimeKind::Dsh;
    let subagents = kind == &AgentRuntimeKind::GrokBuild;
    AgentCapabilities {
        streaming,
        tools: ToolCapability::Native,
        permissions,
        images_input: true,
        images_output: false,
        resume,
        subagents,
        mcp: true,
        models: Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeDescriptor {
    pub kind: AgentRuntimeKind,
    pub label: String,
    pub protocol: RuntimeProtocol,
    /// 要 spawn 的可执行文件。
    pub command: String,
    /// 协议握手前的参数（各家不同，可覆盖）。
    pub args: Vec<String>,
    /// 缺二进制时给用户看的安装指引。
    pub install: Option<String>,
}

/// 内置描述符。字段全部可覆盖，因为同一 harness 的不同版本 ACP 入口参数不同。
#[must_use]
pub fn builtin_descriptors() -> Vec<RuntimeDescriptor> {
    vec![
        RuntimeDescriptor {
            kind: AgentRuntimeKind::Dsh,
            label: "DSH".to_owned(),
            protocol: RuntimeProtocol::Acp,
            command: "dsh".to_owned(),
            args: vec!["--profile".to_owned(), "acp".to_owned()],
            install: Some("npm i -g @roost/dsh".to_owned()),
        },
        RuntimeDescriptor {
            kind: AgentRuntimeKind::GrokBuild,
            label: "Grok Build".to_owned(),
            protocol: RuntimeProtocol::Acp,
            command: "grok".to_owned(),
            args: vec!["agent".to_owned(), "stdio".to_owned()],
            install: Some("见 roost-cloud docs/design/grok-build-local.md".to_owned()),
        },
        RuntimeDescriptor {
            kind: AgentRuntimeKind::ClaudeCode,
            label: "Claude Code".to_owned(),
            protocol: RuntimeProtocol::Acp,
            command: "claude-code-acp".to_owned(),
            args: Vec::new(),
            install: Some("需要 claude-code-acp 适配器".to_owned()),
        },
        RuntimeDescriptor {
            kind: AgentRuntimeKind::Codex,
            label: "Codex".to_owned(),
            protocol: RuntimeProtocol::CodexAppServer,
            command: "codex".to_owned(),
            args: vec!["app-server".to_owned()],
            install: Some("codex-cli（自带 app-server，非 ACP）".to_owned()),
        },
    ]
}

/// 开一个 harness 会话需要的东西。字段对齐 roost-cloud 的 `AgentSessionSpec`。
#[derive(Debug, Clone)]
pub struct AgentSessionSpec {
    pub session_id: String,
    pub thread_id: roostbot_core::ThreadId,
    pub turn_id: roostbot_core::TurnId,
    pub workspace_id: String,
    pub workdir: String,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub mcp_servers: Vec<McpServerRef>,
    pub env: Vec<(String, String)>,
    /// 恢复上一次的 harness 会话状态（`capabilities().resume == true` 才有意义）。
    pub resume_state: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRef {
    pub name: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
}

/// 一个回合要发给 harness 的东西。
#[derive(Debug, Clone)]
pub struct AgentTurn {
    pub turn_id: roostbot_core::TurnId,
    pub prompt: String,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    User,
    Timeout,
    Shutdown,
    Superseded,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOutcome {
    pub stop_reason: String,
    /// 完整文本（流式增量之外的最终值）。
    pub text: String,
    pub tool_calls: u32,
    /// harness 声称调过的工具名，用于"观测证据"。
    pub tools: Vec<String>,
}

/// 接收归一化事件的回调。
///
/// **注意**：这里的 `AgentEvent` 是我们的内部事件，不是 harness 私有协议。
/// 每个 adapter 负责翻译（ACP 的 `session/update`、Codex 的 app-server 通知…）。
pub trait RuntimeSink: Send + Sync {
    fn emit(&self, record: AgentEventRecord);
}

#[async_trait]
pub trait AgentSession: Send + Sync + std::fmt::Debug {
    fn id(&self) -> &str;

    /// 跑一个回合，事件通过 sink 流出。
    async fn send(
        &self,
        turn: AgentTurn,
        sink: &dyn RuntimeSink,
    ) -> Result<PromptOutcome, AgentRuntimeError>;

    async fn cancel(
        &self,
        turn_id: roostbot_core::TurnId,
        reason: CancelReason,
    ) -> Result<(), AgentRuntimeError>;

    async fn close(&self) -> Result<(), AgentRuntimeError>;

    /// 导出可 resume 的状态（不支持就返回 `None`）。
    async fn snapshot(&self) -> Result<Option<serde_json::Value>, AgentRuntimeError>;
}

#[async_trait]
pub trait AgentAdapter: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> &AgentRuntimeKind;

    /// 探测：装没装、版本、有没有登录。
    async fn probe(&self) -> Result<AgentProbe, AgentRuntimeError>;

    fn capabilities(&self) -> AgentCapabilities;

    async fn open_session(
        &self,
        spec: AgentSessionSpec,
    ) -> Result<Box<dyn AgentSession>, AgentRuntimeError>;
}

#[derive(Debug, Error)]
pub enum AgentRuntimeError {
    #[error("harness 未安装: {0}")]
    NotInstalled(String),
    #[error("启动失败: {0}")]
    SpawnFailed(String),
    #[error("协议错误: {0}")]
    Protocol(String),
    #[error("尚未实现: {0}")]
    NotImplemented(String),
    #[error("已取消")]
    Cancelled,
    #[error("会话失败: {0}")]
    SessionFailed(String),
}

impl AgentRuntimeError {
    /// 稳定错误码，给前端按码分支用。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotInstalled(_) => "not_installed",
            Self::SpawnFailed(_) => "spawn_failed",
            Self::Protocol(_) => "protocol_error",
            Self::NotImplemented(_) => "not_implemented",
            Self::Cancelled => "cancelled",
            Self::SessionFailed(_) => "session_failed",
        }
    }
}

/// 便于 adapter 实现者：把内部事件原样转成 record。
#[derive(Debug, Default, Clone, Copy)]
pub struct NullRuntimeSink;

impl RuntimeSink for NullRuntimeSink {
    fn emit(&self, _record: AgentEventRecord) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_serialize_as_kebab_case() {
        assert_eq!(
            serde_json::to_string(&AgentRuntimeKind::ClaudeCode).unwrap(),
            "\"claude-code\""
        );
        assert_eq!(
            serde_json::to_string(&AgentRuntimeKind::GrokBuild).unwrap(),
            "\"grok-build\""
        );
    }

    #[test]
    fn builtin_descriptors_cover_the_four_external_harnesses() {
        // native 是进程内的，不需要 spawn，所以不在描述符表里。
        let kinds: Vec<String> = builtin_descriptors()
            .into_iter()
            .map(|d| d.kind.as_str().to_owned())
            .collect();
        assert_eq!(kinds, ["dsh", "grok-build", "claude-code", "codex"]);
    }

    #[test]
    fn native_runtime_has_full_capabilities() {
        let caps = default_capabilities(&AgentRuntimeKind::Native);
        assert!(caps.streaming);
        assert!(caps.resume);
        assert!(caps.subagents);
        assert_eq!(caps.permissions, PermissionCapability::Bridge);
    }

    #[test]
    fn codex_is_the_only_non_acp_harness() {
        let non_acp: Vec<String> = builtin_descriptors()
            .into_iter()
            .filter(|d| d.protocol == RuntimeProtocol::CodexAppServer)
            .map(|d| d.kind.as_str().to_owned())
            .collect();
        assert_eq!(non_acp, ["codex"]);
    }

    #[test]
    fn capability_defaults_match_the_matrix() {
        // DSH 支持 resume、不声明 subagents；Grok 反之。
        assert!(default_capabilities(&AgentRuntimeKind::Dsh).resume);
        assert!(!default_capabilities(&AgentRuntimeKind::Dsh).subagents);
        assert!(default_capabilities(&AgentRuntimeKind::GrokBuild).subagents);
        assert_eq!(
            default_capabilities(&AgentRuntimeKind::GrokBuild).permissions,
            PermissionCapability::Native
        );
        assert_eq!(
            default_capabilities(&AgentRuntimeKind::Codex).permissions,
            PermissionCapability::Bridge
        );
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(AgentRuntimeError::Cancelled.code(), "cancelled");
        assert_eq!(
            AgentRuntimeError::NotInstalled("x".into()).code(),
            "not_installed"
        );
    }
}

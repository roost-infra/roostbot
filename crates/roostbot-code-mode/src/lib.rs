//! 代码模式（骨架）。
//!
//! 对应 Codex 的 `code-mode`：模型不逐个调工具，而是写一段脚本，脚本里调工具。
//! 它比"一轮一次工具调用"快一个量级，因为循环在本地执行、不经过模型。
//!
//! 与 dsalpha 的 PTC 是同一件事，但运行时可以不同：
//! - **本地 V8**（Codex 的做法）：延迟最低，隔离靠进程/引擎；
//! - **远端沙箱**（dsalpha 的做法）：隔离最强，延迟高。
//!
//! 这里只钉 `CodeRuntime` trait：谁来跑、跑在哪、怎么隔离，都由实现决定。

use roostbot_agent::tool::ToolSpec;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptLanguage {
    /// Codex 用的运行时。
    JavaScript,
    /// dsalpha 的 PTC 用的语言。
    Python,
}

#[derive(Debug, Clone)]
pub struct ScriptRequest {
    pub language: ScriptLanguage,
    pub source: String,
    /// 脚本里可以调用的工具（名字 + schema），实现方负责注入。
    pub tools: Vec<ToolSpec>,
    pub timeout_ms: u64,
}

/// 脚本里发生的一次工具调用（用于审计与回放）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocation {
    pub name: String,
    pub args: serde_json::Value,
    pub ok: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ScriptResult {
    /// 脚本的返回值（通常是 JSON）。
    pub output: Option<serde_json::Value>,
    /// 脚本里发起的所有工具调用，按顺序。
    pub invocations: Vec<ToolInvocation>,
    /// 脚本自己打印的内容。
    pub stdout: String,
}

#[derive(Debug, Error)]
pub enum CodeModeError {
    #[error("运行时不可用: {0}")]
    Unavailable(String),
    #[error("脚本执行失败: {0}")]
    Failed(String),
    #[error("超时（{0} ms）")]
    Timeout(u64),
    #[error("调用了未授权的工具: {0}")]
    ToolNotAllowed(String),
}

#[async_trait::async_trait]
pub trait CodeRuntime: Send + Sync + std::fmt::Debug {
    async fn run(&self, request: ScriptRequest) -> Result<ScriptResult, CodeModeError>;
}

/// 骨架实现：永远返回不可用。等确定"V8 还是远端沙箱"之后再填。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableRuntime;

#[async_trait::async_trait]
impl CodeRuntime for UnavailableRuntime {
    async fn run(&self, _request: ScriptRequest) -> Result<ScriptResult, CodeModeError> {
        Err(CodeModeError::Unavailable(
            "代码模式运行时未接入（V8 或远端沙箱尚未选型）".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skeleton_runtime_reports_unavailable() {
        let err = UnavailableRuntime
            .run(ScriptRequest {
                language: ScriptLanguage::JavaScript,
                source: "return 1".to_owned(),
                tools: Vec::new(),
                timeout_ms: 1_000,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, CodeModeError::Unavailable(_)));
    }

    #[test]
    fn language_serializes_as_snake_case() {
        let json = serde_json::to_string(&ScriptLanguage::JavaScript).unwrap();
        assert_eq!(json, "\"java_script\"");
    }
}

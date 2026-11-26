//! 模型抽象。
//!
//! 这一层**不实现任何厂商协议**：真实实现放在 `roostbot-providers`（待建），
//! 用 `rig-core` 或各厂商 SDK。引擎只认识 `complete()`。

use async_trait::async_trait;
use roostbot_core::CoreError;
use thiserror::Error;

use crate::message::{Message, ToolCall};
use crate::tool::ToolSpec;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// 采样参数由 provider 层解释，引擎不关心语义。
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelResponse {
    pub text: Option<String>,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    /// 结束原因，provider 原样透传（`stop` / `tool_calls` / `length` …）。
    pub finish_reason: Option<String>,
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("模型调用失败: {0}")]
    Upstream(String),
    #[error("模型拒绝: {0}")]
    Refused(String),
    #[error("上下文超长: {0}")]
    ContextOverflow(String),
    #[error("配置错误: {0}")]
    Config(String),
    #[error(transparent)]
    Core(#[from] CoreError),
}

#[async_trait]
pub trait Model: Send + Sync + std::fmt::Debug {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError>;
}

/// 按脚本返回的模型：演示、测试、契约对拍用。
#[derive(Debug, Default)]
pub struct ScriptedModel {
    responses: std::sync::Mutex<std::collections::VecDeque<ModelResponse>>,
}

impl ScriptedModel {
    #[must_use]
    pub fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            responses: std::sync::Mutex::new(responses.into()),
        }
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let mut guard = self.responses.lock().expect("锁未被毒化");
        guard
            .pop_front()
            .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
    }
}

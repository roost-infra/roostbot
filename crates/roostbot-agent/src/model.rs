//! 模型抽象。
//!
//! 这一层**不实现任何厂商协议**：真实实现放在 `roostbot-providers`（待建），
//! 用 `rig-core` 或各厂商 SDK。引擎只认识 `complete()`。

use async_trait::async_trait;
use roostbot_core::CoreError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::message::{Message, ToolCall};
use crate::tool::ToolSpec;

/// 用量口径只有一份，定义在 `roostbot-core`（含 cache 与 estimated）。
///
/// 这里 `pub use` 是为了保持 `roostbot_agent::model::Usage` 路径不变；
/// agent 层不要再定义平行的用量类型（两份类型会让计费口径分叉）。
pub use roostbot_core::Usage;

/// 一次模型调用的输入。
///
/// `Serialize`/`Deserialize` 只服务于 transcript 录制回放（`roostbot-providers`
/// 的 `transcript` 模块）：形状就是引擎发给适配器的东西，不含任何厂商字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRequest {
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    /// 采样参数由 provider 层解释，引擎不关心语义。
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
}

/// 一次模型调用的输出（完整响应，不是增量）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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

impl ModelError {
    /// 重试有没有意义。
    ///
    /// 只有 `Upstream` 可重试（网络错误、429、5xx 都归到这里）；`ContextOverflow`
    /// 重试还是同一段上下文，`Refused` 是模型明确拒绝，重试只会重复烧钱。
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Upstream(_))
    }
}

/// 流式片段。适配器按到达顺序回调；`Text`/`Reasoning` 会被原样变成增量事件。
///
/// 带 `type` 标签是为了 transcript 可读：`{"type":"text","text":"你好"}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "text", rename_all = "snake_case")]
pub enum StreamPiece {
    Text(String),
    Reasoning(String),
}

/// 增量回调。用 `&mut dyn` 而不是 channel：引擎在同一个任务里消费，顺序天然正确。
pub type PieceSink<'a> = &'a mut (dyn FnMut(StreamPiece) + Send);

#[async_trait]
pub trait Model: Send + Sync + std::fmt::Debug {
    /// 一次性拿完整响应。
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError>;

    /// 流式拿响应。默认实现退化成"一次 complete + 一个完整片段"，
    /// 真实适配器（SDK 支持流式时）应当覆盖它。
    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let response = self.complete(request).await?;
        if let Some(reasoning) = &response.reasoning {
            sink(StreamPiece::Reasoning(reasoning.clone()));
        }
        if let Some(text) = &response.text {
            sink(StreamPiece::Text(text.clone()));
        }
        Ok(response)
    }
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

    /// 把文本按字符切碎，模拟真实流式。
    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let response = self.complete(request).await?;
        if let Some(reasoning) = &response.reasoning {
            sink(StreamPiece::Reasoning(reasoning.clone()));
        }
        if let Some(text) = &response.text {
            for chunk in text.chars().collect::<Vec<_>>().chunks(4) {
                sink(StreamPiece::Text(chunk.iter().collect()));
            }
        }
        Ok(response)
    }
}

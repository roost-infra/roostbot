//! 模型抽象。
//!
//! 这一层**不实现任何厂商协议**：真实实现放在 `roostbot-providers`（待建），
//! 用 `rig-core` 或各厂商 SDK。引擎只认识 `complete()`。

use async_trait::async_trait;
use roostbot_core::CoreError;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::message::{Message, ProviderOpaqueBlock, ToolCall};
use crate::tool::ToolSpec;

/// 用量口径只有一份，定义在 `roostbot-core`（含 cache 与 estimated）。
///
/// 这里 `pub use` 是为了保持 `roostbot_agent::model::Usage` 路径不变；
/// agent 层不要再定义平行的用量类型（两份类型会让计费口径分叉）。
pub use roostbot_core::{ModelUsage, Usage};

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
    /// provider 要求原样回传的不透明块（Anthropic thinking + signature）。
    ///
    /// 与 `reasoning` 的区别：`reasoning` 是给人看的思考正文，可以不回传；
    /// 这里的内容**必须**在下一轮请求里原样带回（否则工具循环会被上游拒绝）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opaque: Vec<ProviderOpaqueBlock>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    /// 结束原因，provider 原样透传（`stop` / `tool_calls` / `length` …）。
    pub finish_reason: Option<String>,
}

/// 可重试上游失败的**稳定原因分类**（`model_retries_total{reason}` 的 label）。
///
/// 为什么需要它：prompt 里的错误原文（状态码 + body）是自由文本，不能当 label；
/// provider 适配器在**构造错误的现场**最清楚是 429 / 5xx / 网络还是超时。
/// 取值集合固定，见 `docs/design/observability.md` §4。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryReason {
    /// 429 限流。
    RateLimit,
    /// 5xx（上游服务端错误）。
    Server,
    /// 传输层错误（连接失败 / 流中断）。
    Network,
    /// 请求超时。
    Timeout,
    /// 只有"可重试"但没有更细分类（例如测试适配器 / 旧构造点）。
    Unknown,
}

impl RetryReason {
    /// label 取值（固定小写集合，不做 `format!`）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Server => "server",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Error)]
pub enum ModelError {
    #[error("模型调用失败: {0}")]
    Upstream(String),
    /// 与 [`Self::Upstream`] 同义（可重试），额外带上**有限分类**的重试原因。
    ///
    /// 为什么单列一个变体：行为与 `Upstream` 完全一致（`is_retryable` 相同、
    /// `Display` 相同），只是让 provider 适配器能在**错误构造点**上报分类，
    /// 而不是让指标层去解析错误原文（那会变成第二套协议）。旧构造点继续用
    /// `Upstream`，reason 退化成 `unknown`。
    #[error("模型调用失败: {message}")]
    UpstreamClassified {
        reason: RetryReason,
        message: String,
    },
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
    /// 可重试的上游失败，带稳定的重试原因分类。
    #[must_use]
    pub fn upstream(reason: RetryReason, message: impl Into<String>) -> Self {
        Self::UpstreamClassified {
            reason,
            message: message.into(),
        }
    }

    /// 重试有没有意义。
    ///
    /// 只有上游失败可重试（网络错误、429、5xx 都归到这里）；`ContextOverflow`
    /// 重试还是同一段上下文，`Refused` 是模型明确拒绝，重试只会重复烧钱。
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Upstream(_) | Self::UpstreamClassified { .. })
    }

    /// 重试的**有限分类**（`model_retries_total{reason}` 的 label）。
    ///
    /// 只在 [`Self::is_retryable`] 为真时才有意义；不可重试的错误返回
    /// [`RetryReason::Unknown`]（引擎不会为它们打重试指标）。
    #[must_use]
    pub const fn retry_reason(&self) -> &'static str {
        match self {
            Self::UpstreamClassified { reason, .. } => reason.as_str(),
            // 没有分类信息的可重试失败，以及不可重试的失败：都不猜测原因。
            _ => RetryReason::Unknown.as_str(),
        }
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
    /// 低基数的模型标签（`model.call` span / `model_retries_total{model}` 用）。
    ///
    /// 返回 provider 的 `model_id`（如 `deepseek-chat`），**不是** base_url / key：
    /// 指标与 span 的 label 不允许高基数值。默认 `None` = 未知（测试适配器不必实现），
    /// 调用方会退化成 `"unknown"`。
    fn label(&self) -> Option<&str> {
        None
    }

    /// 这个模型能不能接收图片输入（多模态）。
    ///
    /// 默认 `true`：现有浏览器 / 桌面模型都走 OpenAI 兼容的 `image_url` content
    /// parts。文本专用模型在适配器里覆盖成 `false`，`ImageCapture` 就会退化成
    /// 文字提示（不报错、也不把图片发上线）。
    fn supports_images(&self) -> bool {
        true
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    /// `model_retries_total{reason}` 的 label 必须是有限集合（不能是上游原文）。
    #[test]
    fn retry_reason_is_a_finite_low_cardinality_label() {
        let reasons = [
            ModelError::Upstream("429: rate limited".to_owned()).retry_reason(),
            ModelError::upstream(RetryReason::RateLimit, "429: rate limited").retry_reason(),
            ModelError::upstream(RetryReason::Server, "503: down").retry_reason(),
            ModelError::upstream(RetryReason::Network, "网络错误: reset").retry_reason(),
            ModelError::upstream(RetryReason::Timeout, "timed out").retry_reason(),
            ModelError::Refused("content filter".to_owned()).retry_reason(),
            ModelError::ContextOverflow("too long".to_owned()).retry_reason(),
        ];
        for reason in reasons {
            assert!(
                reason
                    .chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                "reason 必须是稳定的小写 label，实际 {reason:?}"
            );
        }
        assert_eq!(
            ModelError::upstream(RetryReason::RateLimit, "429").retry_reason(),
            "rate_limit"
        );
        assert_eq!(
            ModelError::Upstream("429".to_owned()).retry_reason(),
            "unknown",
            "旧构造点没有分类信息，退化成 unknown 而不是解析错误原文"
        );
    }

    /// 分类变体与 `Upstream` 的行为完全一致（可重试、Display 相同）。
    #[test]
    fn classified_upstream_keeps_the_upstream_contract() {
        let legacy = ModelError::Upstream("429: rate limited".to_owned());
        let classified = ModelError::upstream(RetryReason::RateLimit, "429: rate limited");
        assert_eq!(legacy.to_string(), classified.to_string());
        assert!(legacy.is_retryable());
        assert!(classified.is_retryable());
        assert!(!ModelError::Refused(String::new()).is_retryable());
    }

    /// 默认标签是"未知"，指标/span 退化成 `unknown` 而不是 panic / 高基数值。
    #[test]
    fn model_label_defaults_to_unknown_for_adapters_that_do_not_report_one() {
        assert_eq!(ScriptedModel::new(Vec::new()).label(), None);
    }
}

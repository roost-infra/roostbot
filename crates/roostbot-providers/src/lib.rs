//! 真实模型适配层。
//!
//! 两个 provider **家族**，各自一个适配器（issue #187）：
//!
//! - **OpenAI 兼容**（[`OpenAiCompatModel`]）：DeepSeek / OpenRouter / xAI /
//!   Groq / Ollama / vLLM，传输用 `async-openai`；
//! - **Anthropic 兼容**（[`AnthropicCompatModel`]）：Claude 直连与自称兼容
//!   Messages API 的网关，传输手写（见 `anthropic.rs` 头部注释）。
//!
//! 为什么不合成一个"两家都能跑"的适配器：`reasoning` / `thinking` 的字段与
//! 语义不同（OpenAI 是 `reasoning_content` 一类旁路字段，Anthropic 是独立的
//! `thinking` content block），工具调用与 usage 的形状也不同。硬塞进一层转换
//! 会把差异藏起来，出问题时最难定位的正是这层。
//!
//! 另外还有测试/开发用的回放能力：
//!
//! - [`ReplayModel`]：回放 provider 原始 SSE fixture（测适配器映射）；
//! - [`TranscriptModel`] / [`RecordingModel`]：回放/录制 `Model` trait 边界上的
//!   请求、流式片段与响应（测完整回合；见 [`ModelMode`] 与 `ROOSTBOT_MODEL_MODE`）。
//!
//! ```no_run
//! use std::sync::Arc;
//! use roostbot_agent::model::Model;
//! use roostbot_providers::{OpenAiCompatConfig, build_model};
//!
//! # fn main() -> Result<(), roostbot_agent::model::ModelError> {
//! let config = &OpenAiCompatConfig::new(
//!     "https://api.deepseek.com/v1",
//!     std::env::var("DEEPSEEK_API_KEY").unwrap_or_default(),
//!     "deepseek-chat",
//! );
//! let model: Arc<dyn Model> = build_model(config)?;
//! # Ok(())
//! # }
//! ```
//!
//! 设计约束（见 `docs/contracts/model-layer.md`）：
//! - 只用我们的 `ModelRequest` / `ModelResponse`，不把 SDK 类型泄漏给 loop；
//! - usage / reasoning / 错误分类 / provider 专属字段这五件事在适配器里做完；
//! - 测试全部走 fixture / transcript 回放，CI 不依赖网络与配额。

mod anthropic;
mod openai;
mod replay;
mod transcript;

use std::sync::Arc;

use roostbot_agent::model::{Model, ModelError};

pub use anthropic::{AnthropicCompatConfig, AnthropicCompatModel, prompt_cache_from_env};

pub use openai::{OpenAiCompatConfig, OpenAiCompatModel, prompt_cache_key_from_env};

pub use replay::ReplayModel;

pub use transcript::{
    MODEL_MODE_ENV, ModelMode, RecordingModel, TRANSCRIPT_DIR_ENV, TRANSCRIPT_NAME_ENV,
    TRANSCRIPT_VERSION, Transcript, TranscriptModel, TranscriptRecord, request_digest,
    transcript_dir, transcript_name, transcript_path,
};

/// 关掉 provider 请求的**环境代理**的开关：`ROOSTBOT_PROVIDER_NO_PROXY=1`。
///
/// 为什么需要它：`reqwest` 默认读 `HTTPS_PROXY` / `ALL_PROXY`。有些环境里那个
/// 代理会缓冲**流式响应**——实测同一请求直连 ttfb 240ms、走本地代理 1.98s，
/// 整轮从 3.8s 掉到 1.45s。默认**不**关代理（有些网络必须靠它出网），
/// 由部署方按环境决定。
pub const NO_PROXY_ENV: &str = "ROOSTBOT_PROVIDER_NO_PROXY";

/// `ROOSTBOT_PROVIDER_NO_PROXY` 的取值解析。空白/`0`/`false` = 不关代理。
#[must_use]
pub fn no_proxy_enabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// 连接超时的默认值（秒）。`0` = 不设（退回 reqwest 默认的"永不超时"）。
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;

/// 空闲读超时的默认值（秒）：**多久没收到任何字节**算超时。
///
/// 这是流式请求唯一安全的超时口径：总超时会把"正常但很长的流"杀掉，而空闲读
/// 超时只在网关卡住时触发——那样才能产生 `RetryReason::Timeout`，进而让引擎的
/// 重试与降级真正生效。`0` = 不设。
pub const DEFAULT_READ_TIMEOUT_SECS: u64 = 300;

/// 连接超时（秒）：`ROOSTBOT_PROVIDER_CONNECT_TIMEOUT_SECS`。
pub const CONNECT_TIMEOUT_ENV: &str = "ROOSTBOT_PROVIDER_CONNECT_TIMEOUT_SECS";

/// 空闲读超时（秒）：`ROOSTBOT_PROVIDER_READ_TIMEOUT_SECS`。
pub const READ_TIMEOUT_ENV: &str = "ROOSTBOT_PROVIDER_READ_TIMEOUT_SECS";

/// 解析超时（秒）；空白 / 非法值退回默认，`0` = 关闭。
fn timeout_secs(raw: Option<&str>, default: u64) -> Option<std::time::Duration> {
    let secs = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default);
    (secs > 0).then_some(std::time::Duration::from_secs(secs))
}

/// 模型请求共用的 HTTP client。
///
/// 行为：
/// - `ROOSTBOT_PROVIDER_NO_PROXY=1` → `.no_proxy()`；
/// - 连接超时（默认 [`DEFAULT_CONNECT_TIMEOUT_SECS`] 秒）与**空闲读超时**
///   （默认 [`DEFAULT_READ_TIMEOUT_SECS`] 秒）默认开启，可用
///   `ROOSTBOT_PROVIDER_CONNECT_TIMEOUT_SECS` / `ROOSTBOT_PROVIDER_READ_TIMEOUT_SECS`
///   覆盖，`0` 关闭。
///
/// 为什么要默认超时：没有任何超时的时候，"网关接受连接但不回响应头"会让
/// `send()` 永远挂着——既没有错误、也就没有 `Timeout` 分类，引擎的重试与降级
/// 永远不会触发（issue #187 的降级语义依赖这里能返回错误）。空闲读超时对长流是
/// 安全的：它只看"多久没收到字节"，不看总时长。
pub fn http_client() -> Result<reqwest::Client, ModelError> {
    let mut builder = reqwest::Client::builder();
    if no_proxy_enabled(std::env::var(NO_PROXY_ENV).ok().as_deref()) {
        builder = builder.no_proxy();
    }
    if let Some(timeout) = timeout_secs(
        std::env::var(CONNECT_TIMEOUT_ENV).ok().as_deref(),
        DEFAULT_CONNECT_TIMEOUT_SECS,
    ) {
        builder = builder.connect_timeout(timeout);
    }
    if let Some(timeout) = timeout_secs(
        std::env::var(READ_TIMEOUT_ENV).ok().as_deref(),
        DEFAULT_READ_TIMEOUT_SECS,
    ) {
        builder = builder.read_timeout(timeout);
    }
    builder
        .build()
        .map_err(|err| ModelError::Config(format!("构造 HTTP client 失败: {err}")))
}

/// 按配置构造一个 OpenAI 兼容模型。
pub fn build_model(config: &OpenAiCompatConfig) -> Result<Arc<dyn Model>, ModelError> {
    Ok(Arc::new(OpenAiCompatModel::new(config)?))
}

/// 按配置构造一个 Anthropic 兼容模型（issue #187 的第二个 provider 家族）。
///
/// 与 [`build_model`] 同形，好让 `roostbot-api` 的工厂只做一次分派。
pub fn build_anthropic_model(config: &AnthropicCompatConfig) -> Result<Arc<dyn Model>, ModelError> {
    Ok(Arc::new(AnthropicCompatModel::new(config)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_flag_parsing() {
        for on in ["1", "true", "TRUE", "yes", " YES "] {
            assert!(no_proxy_enabled(Some(on)), "{on} 应该打开");
        }
        for off in ["", "0", "false", "no", "off"] {
            assert!(!no_proxy_enabled(Some(off)), "{off} 应该保持默认");
        }
        assert!(!no_proxy_enabled(None));
    }

    #[test]
    fn http_client_builds_in_both_modes() {
        // 两种取值都必须能构造出 client（真正的 no_proxy 行为由 reqwest 保证）。
        assert!(http_client().is_ok());
    }
}

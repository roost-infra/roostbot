//! 真实模型适配层。
//!
//! 目前只有 **OpenAI 兼容**一个 provider 家族（覆盖 DeepSeek / OpenRouter /
//! xAI / Groq / Ollama / vLLM），外加测试用的 [`ReplayModel`]。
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
//! - 测试全部走 fixture 回放，CI 不依赖网络与配额。

mod openai;
mod replay;

use std::sync::Arc;

use roostbot_agent::model::{Model, ModelError};

pub use openai::{OpenAiCompatConfig, OpenAiCompatModel};
pub use replay::ReplayModel;

/// 按配置构造一个可用的模型。
pub fn build_model(config: &OpenAiCompatConfig) -> Result<Arc<dyn Model>, ModelError> {
    Ok(Arc::new(OpenAiCompatModel::new(config)?))
}

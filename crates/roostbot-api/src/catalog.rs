//! 模型目录：实现已移到 `roostbot-models`，这里保留 API 内的导入路径。

pub use roostbot_models::catalog::*;

// 生产工厂在装配层（见 `api/src/model_factory.rs`），这里保留既有导入路径。
pub use crate::model_factory::ProviderModelFactory;

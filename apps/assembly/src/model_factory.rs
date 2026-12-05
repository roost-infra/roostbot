//! 模型工厂的**生产实现**（装配层）。
//!
//! 它从 `roostbot-models` 搬出来：目录策略（C）不该为了构造真实 client 去依赖
//! `roostbot-providers`（D）。契约 `ModelFactory` 与纯数据仍留在 models，实现放在
//! 装配侧——目前是 api（与 `ProviderRegistry` 等一样，等 L6b 一并下沉到 `apps/*`）。

use std::sync::Arc;

use roostbot_agent::ModelMode;
use roostbot_agent::model::{Model, ModelError};
use roostbot_models::catalog::{LOCAL_PROVIDER, ModelFactory, ProviderKind, ResolvedModel};
use roostbot_models::demo_model::EchoModel;
use roostbot_providers::{
    AnthropicCompatConfig, OpenAiCompatConfig, RecordingModel, TranscriptModel,
    build_anthropic_model, build_model, transcript_name, transcript_path,
};

/// 生产实现：`local` → `EchoModel`，其余走 OpenAI 兼容适配器。
///
/// `ROOSTBOT_MODEL_MODE=record|replay`（见 [`ModelMode`]）在这里生效：
/// - `record`：真实调用照常发生，每次调用追加进 `contract/transcripts/<name>.json`；
/// - `replay`：只读 transcript，**不构造真实 client**；缺失即失败，不会联网。
///
/// transcript 名默认是模型 key，可用 `ROOSTBOT_TRANSCRIPT` 覆盖（一条链路一个文件）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ProviderModelFactory;

impl ModelFactory for ProviderModelFactory {
    fn build(&self, resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        let mode = ModelMode::from_env()?;
        if mode == ModelMode::Replay {
            let name = transcript_name(&resolved.key);
            return Ok(Arc::new(TranscriptModel::from_name(&name)?));
        }
        if resolved.provider == LOCAL_PROVIDER {
            return Ok(Arc::new(EchoModel));
        }
        // issue #187：按 provider 家族分派到各自的适配器。
        //
        // 两家协议形状不同（Anthropic 的 `system` 是顶层字段、思维链是独立的
        // `thinking` block），共用一层"字段转换"只会在最难定位的地方藏差异。
        let model = match resolved.kind {
            ProviderKind::OpenAiCompat => {
                let config = OpenAiCompatConfig::new(
                    resolved.base_url.clone(),
                    resolved.api_key.clone(),
                    resolved.model_id.clone(),
                );
                // 前缀缓存路由键：同一段 system+tools 的请求要落在同一台机器上。
                let mut config = config;
                config.prompt_cache_key = roostbot_providers::prompt_cache_key_from_env();
                build_model(&config)?
            }
            ProviderKind::AnthropicCompat => {
                let config = AnthropicCompatConfig::new(
                    resolved.base_url.clone(),
                    resolved.api_key.clone(),
                    resolved.model_id.clone(),
                );
                // 提示词缓存断点：Anthropic 必须显式打点才有缓存（不打 = 一次都不命中）。
                // 开关读 env 放在装配根，`roostbot-providers` 保持纯。
                let mut config = config;
                config.prompt_cache = roostbot_providers::prompt_cache_from_env();
                build_anthropic_model(&config)?
            }
        };
        if mode == ModelMode::Record {
            let name = transcript_name(&resolved.key);
            return Ok(Arc::new(RecordingModel::from_path(
                model,
                &name,
                transcript_path(&name),
            )?));
        }
        Ok(model)
    }
}

#[cfg(test)]
mod tests {
    use roostbot_agent::ModelMode;
    use roostbot_models::catalog::{ModelCatalog, ModelFactory};

    use super::ProviderModelFactory;

    /// 最小模型目录：一个 `local` provider 的 echo 模型。
    const CATALOG: &str = r#"{
      "default": "echo",
      "providers": { "local": {"base_url": "", "api_key_env": "UNUSED"} },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }"#;

    /// 真实工厂能构造 `local` 模型（进程内 echo，不需要密钥）。
    ///
    /// 这条断言原来是 `api/src/turn.rs` 里的——它跟着工厂一起搬过来：
    /// 控制面不该为了跑断言而依赖 `roostbot-providers`。
    #[test]
    fn builds_the_local_provider_without_network() {
        let catalog = ModelCatalog::from_json(CATALOG).expect("目录合法");
        let resolved = catalog
            .resolve_for_provider("echo", 0, Some("local"))
            .expect("catalog 应能解析 echo/local");
        assert_eq!(resolved.provider, "local");
        // 进程内实现：任何 mode（含 replay）下都不该联网。
        assert!(ProviderModelFactory.build(&resolved).is_ok());
        let _ = ModelMode::from_env();
    }
}

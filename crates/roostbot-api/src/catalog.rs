//! 模型目录：启动时加载 `models.json`，按套餐过滤，回合执行时解析成 `dyn Model`。
//!
//! 契约见 `docs/contracts/model-catalog.md`：
//!
//! - **密钥永不进清单**：清单里只有 `api_key_env` 变量名，密钥在请求时从环境变量读；
//! - **`tier` 是模型属性**：可见性/可用性不写死在配置文件里，按 `plan_tier` 现算；
//! - **`visible: false` 保留在清单里**：灰度/下线中的模型只是不返回给前端；
//! - 文件不存在 → 空目录（不 panic）；清单坏了 → [`CatalogError::Invalid`]，由调用方决定
//!   是失败启动还是回退（`AppState` 在开发模式下回退到进程内 echo）。
//!
//! 测试全部离网：`list_for_tier` 只看环境变量，`ModelFactory` 可注入假工厂。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use roostbot_agent::model::{Model, ModelError};
use roostbot_providers::{
    ModelMode, OpenAiCompatConfig, RecordingModel, TranscriptModel, build_model, transcript_name,
    transcript_path,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::demo_model::EchoModel;

/// 进程内 provider 的名字。它由 [`EchoModel`] 实现，不读取密钥。
pub const LOCAL_PROVIDER: &str = "local";

/// 覆盖清单路径的环境变量（默认仓库根的 `models.json`）。
pub const MODELS_PATH_ENV: &str = "ROOSTBOT_MODELS_PATH";

/// 清单默认文件名。相对路径按**进程工作目录**解析。
pub const DEFAULT_MODELS_FILE: &str = "models.json";

/// `ROOSTBOT_MODEL_MODE=replay`：模型调用不会离开进程（缺失 transcript 直接失败），
/// 所以目录解析阶段不需要 provider key。非法取值留给工厂报错。
fn replay_mode() -> bool {
    ModelMode::from_env().is_ok_and(|mode| mode == ModelMode::Replay)
}

/// 一条模型条目。字段与 `models.json` 一一对应。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelEntry {
    /// 稳定标识：`ThreadSettings.model` 存的就是它。改厂商模型名不动 `key`。
    pub key: String,
    pub display_name: String,
    /// 指向 [`ModelCatalog`] 里的 provider 段。
    pub provider: String,
    /// 厂商真实模型名。
    pub model_id: String,
    /// 最低套餐等级；`0` = 所有人可用。
    pub tier: u32,
    /// `false` 保留在清单里但不返回给前端。
    #[serde(default = "default_visible")]
    pub visible: bool,
    pub context_window: u32,
    /// 空 = 该模型没有推理档位（前端不渲染选择器）。
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
}

const fn default_visible() -> bool {
    true
}

/// provider 连接配置。**只放变量名，不放密钥。**
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderEntry {
    pub base_url: String,
    /// 保存密钥的环境变量名。
    pub api_key_env: String,
}

/// `models.json` 的根对象。
///
/// 字段私有：目录的查询走 [`Self::list_for_tier`] / [`Self::resolve_for`]，
/// 免得调用方绕过 tier / 可见性规则直接拿裸条目。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelCatalog {
    #[serde(default)]
    models: Vec<ModelEntry>,
    #[serde(default)]
    providers: HashMap<String, ProviderEntry>,
    /// 省略模型时用它。空字符串 = 没有默认（例如空目录）。
    #[serde(default)]
    default: String,
}

/// `GET /v1/models` 返回的一条：`available` 与 `locked` 是**现算**的。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelView {
    pub key: String,
    pub display_name: String,
    pub provider: String,
    pub tier: u32,
    pub context_window: u32,
    pub reasoning_efforts: Vec<String>,
    /// `false` = 平台 key 未配置（诚实告诉前端，而不是隐藏）。
    pub available: bool,
    /// `true` = 套餐不够，前端灰显并提示升级。
    pub locked: bool,
}

/// 校验通过、可以直接构造模型的解析结果。
///
/// 带 `api_key`，所以 `Debug` 手写打码：它绝不能出现在日志里。
#[derive(Clone)]
pub struct ResolvedModel {
    pub key: String,
    pub display_name: String,
    pub provider: String,
    pub model_id: String,
    pub tier: u32,
    pub context_window: u32,
    pub reasoning_efforts: Vec<String>,
    pub base_url: String,
    pub api_key: String,
}

impl std::fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedModel")
            .field("key", &self.key)
            .field("provider", &self.provider)
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("api_key", &redact(&self.api_key))
            .finish_non_exhaustive()
    }
}

fn redact(secret: &str) -> String {
    if secret.is_empty() {
        "<未设置>".to_owned()
    } else {
        format!("<已设置 {} 字符>", secret.chars().count())
    }
}

/// 目录错误。API 层把它映射成 400 `model_unavailable`（见 `error.rs`）。
#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("未知模型: {0}")]
    UnknownModel(String),
    #[error("模型需要 tier {tier}，当前套餐 tier {plan}")]
    Locked { tier: u32, plan: u32 },
    #[error("provider 未配置: {0}")]
    ProviderMissing(String),
    /// bot 身份指定的 provider 与目录里该模型的 provider 不一致（批次 6d）。
    ///
    /// 单列一个变体而不是复用 [`Self::ProviderMissing`]：前者是"部署没配这个
    /// provider"，这里是"**这个 bot 要求跑在别的 provider 上**，而目录里那个模型
    /// 不在那里"。两者对客户端的意义不同（换模型 vs 找运维配 provider），
    /// 契约里的 `code` 也不同（`provider_unavailable`）。
    #[error("provider {provider} 下没有模型: {model}")]
    ProviderUnavailable { model: String, provider: String },
    #[error("缺少密钥: 环境变量 {0} 未设置")]
    KeyMissing(String),
    /// 清单读不出来或格式不对。文件**不存在**不算错误，见 [`ModelCatalog::load`]。
    #[error("模型清单无效: {0}")]
    Invalid(String),
}

impl CatalogError {
    /// 契约 §4 的 `reason` 字段取值。
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::UnknownModel(_) => "unknown",
            Self::Locked { .. } => "locked",
            Self::ProviderMissing(_) => "provider_missing",
            Self::ProviderUnavailable { .. } => "provider_unavailable",
            Self::KeyMissing(_) => "key_missing",
            Self::Invalid(_) => "invalid_catalog",
        }
    }
}

impl ModelCatalog {
    /// 从文件加载。**文件不存在**返回空目录（零配置不 panic）；其他 IO / JSON 错误返回
    /// [`CatalogError::Invalid`]。
    pub fn load(path: &Path) -> Result<Self, CatalogError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::from_json(&raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(CatalogError::Invalid(format!(
                "读取 {} 失败: {err}",
                path.display()
            ))),
        }
    }

    /// 从 JSON 字符串加载（测试与 `load` 共用）。会校验 `default` 与重复 key。
    pub fn from_json(raw: &str) -> Result<Self, CatalogError> {
        let catalog: Self = serde_json::from_str(raw)
            .map_err(|err| CatalogError::Invalid(format!("解析 JSON 失败: {err}")))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// 开发/测试兜底：只有一个进程内 echo 模型。`AppState` 在清单缺失时用它，
    /// 保证 `cargo run` 零配置也能发消息。
    #[must_use]
    pub fn dev_echo() -> Self {
        Self {
            models: vec![ModelEntry {
                key: "echo".to_owned(),
                display_name: "Echo (dev)".to_owned(),
                provider: LOCAL_PROVIDER.to_owned(),
                model_id: "echo".to_owned(),
                tier: 0,
                visible: true,
                context_window: 128_000,
                reasoning_efforts: Vec::new(),
            }],
            providers: HashMap::from([(
                LOCAL_PROVIDER.to_owned(),
                ProviderEntry {
                    base_url: "http://localhost:0".to_owned(),
                    api_key_env: "ROOSTBOT_LOCAL_API_KEY".to_owned(),
                },
            )]),
            default: "echo".to_owned(),
        }
    }

    /// 省略 `model` 时用哪个 key。空字符串表示目录里没有默认模型。
    #[must_use]
    pub fn default_key(&self) -> &str {
        &self.default
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// 按套餐过滤后的清单：`visible: false` 不返回；`tier > plan` 返回但 `locked: true`；
    /// provider key 未配置 → `available: false`。**不隐藏**。
    #[must_use]
    pub fn list_for_tier(&self, plan_tier: u32) -> Vec<ModelView> {
        self.models
            .iter()
            .filter(|entry| entry.visible)
            .map(|entry| ModelView {
                key: entry.key.clone(),
                display_name: entry.display_name.clone(),
                provider: entry.provider.clone(),
                tier: entry.tier,
                context_window: entry.context_window,
                reasoning_efforts: entry.reasoning_efforts.clone(),
                available: self.provider_available(&entry.provider),
                locked: entry.tier > plan_tier,
            })
            .collect()
    }

    /// 解析一个 key，不检查套餐（等价于 `plan = u32::MAX`）。
    pub fn resolve(&self, key: &str) -> Result<ResolvedModel, CatalogError> {
        self.resolve_for(key, u32::MAX)
    }

    /// 解析 + 套餐校验。顺序与契约 §4 一致：**存在 → visible → tier → provider key**。
    pub fn resolve_for(&self, key: &str, plan_tier: u32) -> Result<ResolvedModel, CatalogError> {
        self.resolve_for_provider(key, plan_tier, None)
    }

    /// 解析 + 套餐校验 + **bot 的 provider 约束**（批次 6d）。
    ///
    /// `provider` 是 `bots.provider`：`None`（或空白）= 不约束，行为与
    /// [`Self::resolve_for`] 完全一样。
    ///
    /// 有值时它是**硬约束**，不是提示：
    /// - 目录里该模型的 provider 与它不一致 → [`CatalogError::ProviderUnavailable`]
    ///   （**不静默忽略 bot 的 provider**，也不偷偷用别的 provider 跑）；
    /// - 一致 → 照常解析（密钥、base_url 都取自该 provider 段）。
    ///
    /// 检查放在 tier 之前：provider 是"以谁的身份跑"的一部分，先于套餐可见性
    /// ——一个跑错 provider 的回合不该先被 402 式的套餐错误挡住。
    pub fn resolve_for_provider(
        &self,
        key: &str,
        plan_tier: u32,
        provider: Option<&str>,
    ) -> Result<ResolvedModel, CatalogError> {
        let entry = self
            .models
            .iter()
            .find(|entry| entry.key == key && entry.visible)
            .ok_or_else(|| CatalogError::UnknownModel(key.to_owned()))?;

        if let Some(requested) = provider.map(str::trim).filter(|name| !name.is_empty())
            && entry.provider != requested
        {
            return Err(CatalogError::ProviderUnavailable {
                model: key.to_owned(),
                provider: requested.to_owned(),
            });
        }

        if entry.tier > plan_tier {
            return Err(CatalogError::Locked {
                tier: entry.tier,
                plan: plan_tier,
            });
        }

        let provider = self
            .providers
            .get(&entry.provider)
            .ok_or_else(|| CatalogError::ProviderMissing(entry.provider.clone()))?;

        let api_key = if entry.provider == LOCAL_PROVIDER || replay_mode() {
            // 进程内模型不需要凭据；replay 也只读 transcript，请求不会离开进程。
            String::new()
        } else {
            self.api_key(&entry.provider)
                .ok_or_else(|| CatalogError::KeyMissing(provider.api_key_env.clone()))?
        };

        Ok(ResolvedModel {
            key: entry.key.clone(),
            display_name: entry.display_name.clone(),
            provider: entry.provider.clone(),
            model_id: entry.model_id.clone(),
            tier: entry.tier,
            context_window: entry.context_window,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            base_url: provider.base_url.clone(),
            api_key,
        })
    }

    /// provider 的 key 是否已配置。`local` 永远可用；replay 不需要 key。
    fn provider_available(&self, provider: &str) -> bool {
        if provider == LOCAL_PROVIDER || replay_mode() {
            return true;
        }
        self.api_key(provider).is_some()
    }

    /// 清单里配置了该 provider 吗。
    ///
    /// 批次 9a 的 `GET /providers/{provider}/models` 用它区分"未知 provider"（404）
    /// 与"已知但当前没有模型"（空列表）。**不暴露 `api_key_env` 与密钥**。
    #[must_use]
    pub fn has_provider(&self, provider: &str) -> bool {
        self.providers.contains_key(provider)
    }

    /// 该 provider 在清单里的服务根地址。未配置 → `None`。
    ///
    /// `POST /keys/test` 用它决定默认打到哪；**不暴露 `api_key_env`**。
    #[must_use]
    pub fn provider_base_url(&self, provider: &str) -> Option<&str> {
        self.providers
            .get(provider)
            .map(|entry| entry.base_url.as_str())
    }

    /// 该 provider 的第一个模型 id（`POST /keys/test` 的一次推理调用用它）。
    #[must_use]
    pub fn first_model_id_for_provider(&self, provider: &str) -> Option<&str> {
        self.models
            .iter()
            .find(|entry| entry.provider == provider && entry.visible)
            .map(|entry| entry.model_id.as_str())
    }

    /// 某个模型 key 的上下文窗口（`GET /threads/{id}/usage` 的分母）。
    ///
    /// 只回答"目录里这个模型有多大"，**不校验套餐 / 不要求 provider 密钥**：
    /// 用量状态栏对一条历史线程也要能显示占比，不能因为用户当前套餐不够
    /// 或密钥临时没配就变成未知。未知 key 返回 `None`（不是 0）。
    #[must_use]
    pub fn context_window(&self, key: &str) -> Option<u32> {
        self.models
            .iter()
            .find(|entry| entry.key == key && entry.visible)
            .map(|entry| entry.context_window)
    }

    /// 清单里有没有这个模型 key（不看套餐 / 不要求 provider 密钥）。
    ///
    /// 子代理编辑用它校验 `model` 字段：这里只回答"这个 key 存在吗"，
    /// 不该因为部署没配该 provider 的 key 就把一个合法模型判成未知。
    #[must_use]
    pub fn has_model(&self, key: &str) -> bool {
        self.models
            .iter()
            .any(|entry| entry.key == key && entry.visible)
    }

    /// 某个 provider 的模型清单（按套餐过滤，规则同 [`Self::list_for_tier`]）。
    #[must_use]
    pub fn list_for_provider(&self, provider: &str, plan_tier: u32) -> Vec<ModelView> {
        self.list_for_tier(plan_tier)
            .into_iter()
            .filter(|model| model.provider == provider)
            .collect()
    }

    /// 本部署是否**自带**可用的 provider 密钥（`deployment_serves`）。
    ///
    /// 语义：部署的配置里有至少一个 provider 的 env 密钥非空——即"用户不需要自带
    /// 密钥也能跑默认模型"。没有密钥的 provider 不算（它连第一个请求都发不出去）。
    #[must_use]
    pub fn deployment_serves(&self) -> bool {
        self.providers
            .keys()
            .any(|provider| self.api_key(provider).is_some())
    }

    /// 读取 provider 的密钥；未配置/空白视为缺失。
    fn api_key(&self, provider: &str) -> Option<String> {
        let entry = self.providers.get(provider)?;
        let value = std::env::var(&entry.api_key_env).ok()?;
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn validate(&self) -> Result<(), CatalogError> {
        let mut seen = std::collections::HashSet::with_capacity(self.models.len());
        for entry in &self.models {
            if !seen.insert(entry.key.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "模型 key 重复: {}",
                    entry.key
                )));
            }
        }
        if !self.default.is_empty() {
            let found = self.models.iter().find(|entry| entry.key == self.default);
            match found {
                Some(entry) if entry.visible => {}
                Some(_) => {
                    return Err(CatalogError::Invalid(format!(
                        "default 指向不可见的模型: {}",
                        self.default
                    )));
                }
                None => {
                    return Err(CatalogError::Invalid(format!(
                        "default 指向不存在的模型: {}",
                        self.default
                    )));
                }
            }
        }
        Ok(())
    }
}

/// 模型工厂：把目录解析结果变成可跑的 `dyn Model`。
///
/// 抽成 trait 是为了让测试注入假工厂（`EchoModel` / `ScriptedModel`），**不打网络**。
pub trait ModelFactory: Send + Sync + std::fmt::Debug {
    fn build(&self, resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError>;
}

/// 生产实现：`local` → [`EchoModel`]，其余走 OpenAI 兼容适配器。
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
        let config = OpenAiCompatConfig::new(
            resolved.base_url.clone(),
            resolved.api_key.clone(),
            resolved.model_id.clone(),
        );
        let model = build_model(&config)?;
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

/// 固定返回同一个模型的工厂：给旧的 `AppState::with_components` 与测试用。
#[derive(Debug)]
pub struct FixedModelFactory {
    model: Arc<dyn Model>,
}

impl FixedModelFactory {
    #[must_use]
    pub fn new(model: Arc<dyn Model>) -> Self {
        Self { model }
    }
}

impl ModelFactory for FixedModelFactory {
    fn build(&self, _resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        Ok(self.model.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试清单：echo 是 local 默认；hidden 不可见；premium 需要 tier 3；
    /// needs-key 指向一个**故意不存在**的环境变量。
    fn catalog() -> ModelCatalog {
        ModelCatalog::from_json(
            r#"
            {
              "default": "echo",
              "models": [
                {"key":"echo","display_name":"Echo (dev)","provider":"local",
                 "model_id":"echo","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]},
                {"key":"hidden","display_name":"Hidden","provider":"local",
                 "model_id":"hidden","tier":0,"visible":false,
                 "context_window":128000,"reasoning_efforts":[]},
                {"key":"premium","display_name":"Premium","provider":"cloud",
                 "model_id":"premium","tier":3,"visible":true,
                 "context_window":200000,"reasoning_efforts":["low","high"]},
                {"key":"needs-key","display_name":"Needs Key","provider":"cloud",
                 "model_id":"cloud-model","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]}
              ],
              "providers": {
                "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
                "cloud": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_TEST_KEY_DEFINITELY_NOT_SET"}
              }
            }
            "#,
        )
        .expect("测试清单是合法 JSON")
    }

    #[test]
    fn catalog_load_missing_file_gives_empty_catalog() {
        let path = std::env::temp_dir().join(format!(
            "roostbot-missing-models-{}.json",
            uuid::Uuid::now_v7()
        ));
        assert!(!path.exists());

        let catalog = ModelCatalog::load(&path).expect("文件不存在不是错误");
        assert!(catalog.is_empty());
        assert_eq!(catalog.default_key(), "");
        assert!(catalog.list_for_tier(0).is_empty());
        assert!(matches!(
            catalog.resolve("echo"),
            Err(CatalogError::UnknownModel(key)) if key == "echo"
        ));
    }

    #[test]
    fn catalog_filters_invisible() {
        let keys: Vec<String> = catalog()
            .list_for_tier(0)
            .into_iter()
            .map(|view| view.key)
            .collect();
        assert!(!keys.contains(&"hidden".to_owned()), "不可见模型不该返回");
        assert_eq!(keys.len(), 3, "其余三条都应返回：{keys:?}");
    }

    #[test]
    fn list_marks_locked_when_tier_exceeds_plan() {
        let views = catalog().list_for_tier(0);
        let premium = views
            .iter()
            .find(|view| view.key == "premium")
            .expect("套餐不够也要返回，只是 locked");
        assert!(premium.locked);
        let echo = views.iter().find(|view| view.key == "echo").unwrap();
        assert!(!echo.locked);

        // 套餐满足后不再锁。
        let upgraded = catalog().list_for_tier(3);
        assert!(
            !upgraded
                .iter()
                .find(|view| view.key == "premium")
                .unwrap()
                .locked
        );
    }

    #[test]
    fn list_marks_unavailable_when_key_env_missing() {
        let views = catalog().list_for_tier(0);
        let needs_key = views
            .iter()
            .find(|view| view.key == "needs-key")
            .expect("key 缺失也要返回，只是 available: false");
        assert!(!needs_key.available);

        let echo = views.iter().find(|view| view.key == "echo").unwrap();
        assert!(echo.available, "local 模型不需要密钥");

        // 解析时同样拒绝，且原因是 key_missing。
        assert!(matches!(
            catalog().resolve("needs-key"),
            Err(CatalogError::KeyMissing(env)) if env == "ROOSTBOT_TEST_KEY_DEFINITELY_NOT_SET"
        ));
    }

    /// 8) bot 的 provider 与目录一致：行为与不带 override 完全一样。
    #[test]
    fn provider_override_accepts_the_same_provider() {
        let resolved = catalog()
            .resolve_for_provider("echo", 0, Some("local"))
            .expect("provider 一致应可解析");
        assert_eq!(resolved.provider, "local");
        assert_eq!(resolved.key, "echo");
        // 空白 = 不约束（PATCH 存成 "" 的 old client）。
        assert!(
            catalog()
                .resolve_for_provider("echo", 0, Some("  "))
                .is_ok()
        );
        assert!(catalog().resolve_for_provider("echo", 0, None).is_ok());
    }

    /// 9) bot.provider 与模型所属 provider 不一致：**明确报错**，不静默换 provider。
    #[test]
    fn provider_override_rejects_a_model_from_another_provider() {
        let err = catalog()
            .resolve_for_provider("echo", 0, Some("cloud"))
            .expect_err("echo 属于 local，不能按 cloud 解析");
        assert!(
            matches!(
                err,
                CatalogError::ProviderUnavailable { ref model, ref provider }
                    if model == "echo" && provider == "cloud"
            ),
            "实际: {err:?}"
        );
        assert_eq!(err.reason(), "provider_unavailable");
    }

    #[test]
    fn resolve_rejects_locked_model_before_key_check() {
        assert!(matches!(
            catalog().resolve_for("premium", 0),
            Err(CatalogError::Locked { tier: 3, plan: 0 })
        ));
    }
}

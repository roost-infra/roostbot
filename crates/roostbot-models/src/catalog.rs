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

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use roostbot_agent::model::{Model, ModelError};
use roostbot_providers::{
    AnthropicCompatConfig, ModelMode, OpenAiCompatConfig, RecordingModel, TranscriptModel,
    build_anthropic_model, build_model, transcript_name, transcript_path,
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

/// 清单路径：`ROOSTBOT_MODELS_PATH` 优先，否则进程工作目录下的 `models.json`。
#[must_use]
pub fn catalog_path() -> std::path::PathBuf {
    std::env::var(MODELS_PATH_ENV).map_or_else(
        |_| std::path::PathBuf::from(DEFAULT_MODELS_FILE),
        std::path::PathBuf::from,
    )
}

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
    /// 降级链（issue #187）：这个模型跑不动时依次尝试的 catalog key。
    ///
    /// 链**不传递**：候选集合恒等于 `[自己] + 这里列出的 key`，不递归展开候选
    /// 自己的 `fallbacks`（否则"谁先谁后"取决于遍历顺序，运维看不出来）。
    /// 同 provider 的候选排前面是配置者的责任（ADR 0031）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
}

const fn default_visible() -> bool {
    true
}

/// 启动清单里的模型角色（issue #244）。
///
/// 角色只决定"哪类任务用哪个 key"，不改变模型条目的套餐 / 可见性规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelRole {
    /// 对话主模型（`default`）。
    Default,
    /// 后台任务（标题 / 摘要 / 记忆）；空 = 跟随主模型。
    Background,
    /// 上下文压缩；空 = 跟随主模型（会话自己的模型）。
    Compaction,
    /// 抓取 / 检索类后台任务；空 = 跟随 background。
    Fetch,
}

/// 角色解析后的默认 key（`GET /api/v1/models` 的 `system_defaults` 直接用它）。
///
/// 空角色已经按回退规则展开，所以这里每个字段都是**可直接解析**的 key。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RoleDefaults {
    pub default_model: String,
    pub background_model: String,
    pub compaction_model: String,
    pub fetch_model: String,
    pub fallback_models: Vec<String>,
}

/// 非空（去首尾空白）的配置值；空 = 该角色没有显式配置。
fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// provider 家族（issue #187）。
///
/// 两家协议形状**结构性地不同**（`reasoning`/`thinking` 的字段与语义、工具调用、
/// usage 字段），所以各有一个适配器，而不是一层"两边都能跑"的字段映射
/// （见 `crates/roostbot-providers/src/anthropic.rs` 头部注释与 ADR 0031）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenAI 兼容（chat-completions）：DeepSeek / OpenRouter / xAI / Groq / …。
    ///
    /// **默认值**：旧清单里不写 `kind` 的 provider 全部落在这里，一个字都不用改。
    #[default]
    OpenAiCompat,
    /// Anthropic 兼容（Messages API）：Claude 直连与自称兼容的网关。
    AnthropicCompat,
}

impl ProviderKind {
    /// 前端目录的 `sdk` 缺省值：协议家族，不是厂商名。
    const fn sdk_name(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai",
            Self::AnthropicCompat => "anthropic",
        }
    }
}

/// 前端模型接入页的接入方式，与 `ProviderCatalogEntry.access_type` 对齐。
///
/// 三组展示由它决定：`api_key`（自带 key）、`coding_plan`（订阅）、`local`
/// （本地服务器）；`oauth` 是另一条登录链路。本部署没有配置的组**不返回**
/// 编造条目，前端据此隐藏空组（issue #241）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccessType {
    /// 用户填自己的 API key。
    ApiKey,
    /// 订阅式编码套餐：key 由订阅签发，仍落在 `user_api_keys`。
    CodingPlan,
    /// OAuth 登录换取的凭据（不走 API key 表）。
    ///
    /// 显式 `rename`：serde 的 `snake_case` 会把 `OAuth` 拆成 `o_auth`，
    /// 而前端契约是 `oauth`。
    #[serde(rename = "oauth")]
    OAuth,
    /// 本地服务器：不需要平台密钥，地址由用户填。
    Local,
}

impl ProviderAccessType {
    /// 这种接入方式是否把凭据存在 `user_api_keys`（用户的 key）。
    const fn takes_a_key(self) -> bool {
        matches!(self, Self::ApiKey | Self::CodingPlan)
    }

    /// 没在清单里写 `byok_eligible` 时的默认值：能存 key 的才允许 BYOK。
    const fn default_byok_eligible(self) -> bool {
        self.takes_a_key()
    }
}

/// provider 连接配置。**只放变量名，不放密钥。**
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProviderEntry {
    /// 服务端连接地址：只用于发请求，**永不**出现在 `/models` 响应里。
    pub base_url: String,
    /// 显式声明给客户端看的连接地址（可选）。
    ///
    /// 与 `base_url` 分开：部署可能把私有网关地址放在 `base_url` 里，只有这里
    /// 声明过的地址才会进 `provider_catalog`，避免把内网地址暴露给所有登录用户。
    pub client_base_url: Option<String>,
    /// 保存密钥的环境变量名。
    pub api_key_env: String,
    /// 适配器家族。缺省 = OpenAI 兼容（旧清单兼容）。
    #[serde(default)]
    pub kind: ProviderKind,
    /// 前端目录展示名；缺省 = provider 名（旧清单不用改一个字）。
    pub display_name: Option<String>,
    /// 接入方式；缺省：`local` → 本地，其余 → API key。
    pub access_type: Option<ProviderAccessType>,
    /// 是否允许用户添加自己的 key；缺省按 `access_type` 推断。
    pub byok_eligible: Option<bool>,
    /// 同组品牌键（一个 brand 下的 plan / region 共用）；缺省 = provider 名。
    pub brand_key: Option<String>,
    /// 区内变体标记（前端按它排序）；没有就不写。
    pub region: Option<String>,
    /// 前端目录的协议名；缺省按 `kind` 推断（`openai` / `anthropic`）。
    pub sdk: Option<String>,
    /// 这个连接提供哪个 provider 的清单模型；缺省由前端回退到 `brand_key`。
    pub models_from: Option<String>,
    /// 服务器自己列模型（本地服务器）；缺省：本地接入为 `true`，其余 `false`。
    pub dynamic_models: Option<bool>,
    /// 选择器里的分组键（一个 brand 下有多个 plan 时用）；缺省自成一档。
    pub group: Option<String>,
    /// 分组展示名；缺省 = 组内条目的 `display_name`。
    pub group_display_name: Option<String>,
    /// 前端选择器排序用的类别（`closed_source` / `open_source` / `inference`）。
    pub category: Option<String>,
}

/// `models.json` 的根对象。
///
/// 字段私有：目录的查询走 [`Self::list_for_tier`] / [`Self::resolve_for`]，
/// 免得调用方绕过 tier / 可见性规则直接拿裸条目。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelCatalog {
    #[serde(default)]
    models: Vec<ModelEntry>,
    /// `BTreeMap`：目录输出（`provider_catalog` / `key_candidates`）按 provider 名稳定排序。
    #[serde(default)]
    providers: BTreeMap<String, ProviderEntry>,
    /// 省略模型时用它。空字符串 = 没有默认（例如空目录）。
    #[serde(default)]
    default: String,
    /// 后台任务（标题 / 摘要 / 记忆）的角色模型 key；空 = 跟随 `default`。
    #[serde(default)]
    background: String,
    /// 上下文压缩的角色模型 key；空 = 跟随 `default`（会话自己的模型）。
    #[serde(default)]
    compaction: String,
    /// 抓取 / 检索类后台任务的角色模型 key；空 = 跟随 `background`。
    #[serde(default)]
    fetch: String,
    /// 部署级降级候选（issue #244）：追加在每个模型自己的 `fallbacks` 之后。
    ///
    /// 与条目级 `fallbacks` 一样，链**不传递**；候选必须是存在且可见的 key
    /// （启动时校验）。它可以包含 `default`：对 background / compaction 等角色
    /// 模型来说，"退回主模型"是一个合法候选，运行时按"与主模型相同则跳过"处理。
    #[serde(default)]
    fallback: Vec<String>,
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

/// `GET /models` 的 `provider_catalog` 一条：前端模型接入页的诚实子集。
///
/// 只放部署清单里**真实存在**的字段；`api_key_env`、密钥与服务端连接地址
/// （`ProviderEntry::base_url`）永不出现——客户端只看到显式声明的
/// `client_base_url`。前端 `ProviderCatalogEntry` 里本部署没有的概念
/// （`region_variants` / `routes` / `use_response_api`）不写，让前端走缺省。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCatalogEntry {
    pub provider: String,
    pub display_name: String,
    pub access_type: ProviderAccessType,
    pub brand_key: String,
    pub byok_eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdk: Option<String>,
    /// 部署显式声明的客户端可见地址；服务端 `base_url` 永不外发。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_models: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// `GET /models` 的 `key_candidates` 一条（前端 `KeyCandidates`）。
///
/// `slugs` 是找 key 时按顺序尝试的 provider slug，`shared` 是厂商把 key 当作
/// 同一个签发的那些。本部署的 `user_api_keys` 以 provider slug 为主键，没有
/// 跨 slug 共享的历史，所以两者都只有 provider 自己。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyCandidates {
    pub slugs: Vec<String>,
    pub shared: Vec<String>,
}

/// 校验通过、可以直接构造模型的解析结果。
///
/// 带 `api_key`，所以 `Debug` 手写打码：它绝不能出现在日志里。
#[derive(Clone)]
pub struct ResolvedModel {
    pub key: String,
    pub display_name: String,
    pub provider: String,
    /// 该 provider 的适配器家族（决定用哪个 SDK / 协议）。
    pub kind: ProviderKind,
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

/// 一条解析好的降级链（issue #187）：`primary` + 可用的候选（按清单顺序）。
#[derive(Debug, Clone)]
pub struct ResolvedChain {
    pub primary: ResolvedModel,
    pub fallbacks: Vec<ResolvedModel>,
}

fn redact(secret: &str) -> String {
    if secret.is_empty() {
        "<未设置>".to_owned()
    } else {
        format!("<已设置 {} 字符>", secret.chars().count())
    }
}

/// 清单没写 `access_type` 时的推断：进程内 `local` 是本地接入，其余是 API key。
fn inferred_access_type(provider: &str, entry: &ProviderEntry) -> ProviderAccessType {
    entry.access_type.unwrap_or_else(|| {
        if provider == LOCAL_PROVIDER {
            ProviderAccessType::Local
        } else {
            ProviderAccessType::ApiKey
        }
    })
}

/// 一条 provider 目录。缺省值只来自清单事实，不随请求或用户变化。
fn provider_catalog_entry(provider: &str, entry: &ProviderEntry) -> ProviderCatalogEntry {
    let access_type = inferred_access_type(provider, entry);
    ProviderCatalogEntry {
        provider: provider.to_owned(),
        display_name: entry
            .display_name
            .clone()
            .unwrap_or_else(|| provider.to_owned()),
        access_type,
        brand_key: entry
            .brand_key
            .clone()
            .unwrap_or_else(|| provider.to_owned()),
        byok_eligible: entry
            .byok_eligible
            .unwrap_or_else(|| access_type.default_byok_eligible()),
        region: entry.region.clone(),
        sdk: Some(
            entry
                .sdk
                .clone()
                .unwrap_or_else(|| entry.kind.sdk_name().to_owned()),
        ),
        // 只透传部署显式声明的客户端可见地址；服务端 `base_url` 永不外发，
        // 免得把私有网关地址暴露给所有登录用户。
        base_url: entry
            .client_base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned),
        models_from: entry.models_from.clone(),
        // 只透传清单：不替部署编造"这个服务器会自己列模型"。
        dynamic_models: entry.dynamic_models,
        group: entry.group.clone(),
        group_display_name: entry.group_display_name.clone(),
        category: entry.category.clone(),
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
    /// 按部署约定加载清单（入口用）：`ROOSTBOT_MODELS_PATH` 优先，否则工作目录下的
    /// `models.json`。
    ///
    /// 与 [`Self::load`] 的区别只有一个，但很关键：**清单无效 = `Err`**，由入口
    /// （`apps/server`）转成启动失败。issue #187 的验收要求"fallback 指向不存在的
    /// key → 启动报错"——那条链路只会在主模型 429 的那一刻才被走到，等到那时运维
    /// 早已不在现场。
    ///
    /// 文件缺失 / 为空仍然回退进程内 echo（零配置开发与 `cargo run` 的体验不变）。
    pub fn load_strict() -> Result<Self, CatalogError> {
        let path = catalog_path();
        let catalog = Self::load(&path)?;
        if catalog.is_empty() {
            tracing::warn!(
                path = %path.display(),
                "模型清单不存在或为空；回退到进程内 echo 模型（零配置开发）"
            );
            return Ok(Self::dev_echo());
        }
        Ok(catalog)
    }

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
                fallbacks: Vec::new(),
            }],
            providers: BTreeMap::from([(
                LOCAL_PROVIDER.to_owned(),
                ProviderEntry {
                    base_url: "http://localhost:0".to_owned(),
                    api_key_env: "ROOSTBOT_LOCAL_API_KEY".to_owned(),
                    ..ProviderEntry::default()
                },
            )]),
            default: "echo".to_owned(),
            background: String::new(),
            compaction: String::new(),
            fetch: String::new(),
            fallback: Vec::new(),
        }
    }

    /// 省略 `model` 时用哪个 key。空字符串表示目录里没有默认模型。
    #[must_use]
    pub fn default_key(&self) -> &str {
        &self.default
    }

    /// 某个角色的**有效** key：显式配置优先，否则按回退规则展开。
    ///
    /// 回退规则与前端设置页的占位文案一致：
    /// - `background` 空 → `default`（跟随主模型）；
    /// - `compaction` 空 → `default`（follows the conversation's own model）；
    /// - `fetch` 空 → `background`（follows the second model）。
    #[must_use]
    pub fn role_key(&self, role: ModelRole) -> &str {
        match role {
            ModelRole::Default => &self.default,
            ModelRole::Background => self.background_key(),
            ModelRole::Compaction => self.compaction_key(),
            ModelRole::Fetch => self.fetch_key(),
        }
    }

    /// 后台任务（标题 / 摘要 / 记忆）的有效模型 key。
    #[must_use]
    pub fn background_key(&self) -> &str {
        non_empty(&self.background).unwrap_or(&self.default)
    }

    /// 上下文压缩的有效模型 key。
    #[must_use]
    pub fn compaction_key(&self) -> &str {
        non_empty(&self.compaction).unwrap_or(&self.default)
    }

    /// 抓取 / 检索类后台任务的有效模型 key。
    #[must_use]
    pub fn fetch_key(&self) -> &str {
        non_empty(&self.fetch).unwrap_or_else(|| self.background_key())
    }

    /// 部署级降级候选（追加在每个模型自己的 `fallbacks` 之后）。
    #[must_use]
    pub fn fallback_keys(&self) -> &[String] {
        &self.fallback
    }

    /// 各角色的有效 key，给 `system_defaults` / 启动日志用。
    #[must_use]
    pub fn role_defaults(&self) -> RoleDefaults {
        RoleDefaults {
            default_model: self.default.clone(),
            background_model: self.background_key().to_owned(),
            compaction_model: self.compaction_key().to_owned(),
            fetch_model: self.fetch_key().to_owned(),
            fallback_models: self.fallback.clone(),
        }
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
            kind: provider.kind,
            model_id: entry.model_id.clone(),
            tier: entry.tier,
            context_window: entry.context_window,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            base_url: provider.base_url.clone(),
            api_key,
        })
    }

    /// 解析某个角色的**完整降级链**（issue #244）。
    ///
    /// 角色 key 先按 [`Self::role_key`] 的回退规则展开，再走
    /// [`Self::resolve_chain`]：角色模型自己的 `fallbacks` 在前，部署级
    /// `fallback` 在后。
    pub fn resolve_role_chain(
        &self,
        role: ModelRole,
        plan_tier: u32,
        provider: Option<&str>,
    ) -> Result<ResolvedChain, CatalogError> {
        self.resolve_chain(self.role_key(role), plan_tier, provider)
    }

    /// 解析出一条**完整降级链**（issue #187）：主模型在前，候选按清单顺序跟上。
    ///
    /// 候选顺序 = 模型自己的 `fallbacks`，然后是部署级 `fallback`（issue #244）。
    /// 两者都是"这个 key 跑不动时还能跑什么"，部署级列表给所有模型一个共同兜底；
    /// 重复的候选只保留第一次出现。
    ///
    /// 主模型照旧走 [`Self::resolve_for_provider`]（它失败就是原来的 400），
    /// 候选则**逐条尽力而为**：因为套餐不够 / 密钥没配 / bot 的 provider 约束而被
    /// 解析掉的候选，跳过并 `warn!`，不让整条链起不来。理由：套餐是用户属性、
    /// 密钥是部署的临时状态，它们不该让一个本来能跑的回合直接失败；而"候选 key
    /// 写错了"这种事在启动时已经被 [`Self::validate`] 拒掉了。
    pub fn resolve_chain(
        &self,
        key: &str,
        plan_tier: u32,
        provider: Option<&str>,
    ) -> Result<ResolvedChain, CatalogError> {
        let primary = self.resolve_for_provider(key, plan_tier, provider)?;
        let Some(entry) = self
            .models
            .iter()
            .find(|entry| entry.key == key && entry.visible)
        else {
            // `resolve_for_provider` 刚成功过，走到这里只可能是清单被并发改过。
            return Ok(ResolvedChain {
                primary,
                fallbacks: Vec::new(),
            });
        };
        let candidates = entry.fallbacks.iter().chain(self.fallback.iter());
        let mut fallbacks: Vec<ResolvedModel> =
            Vec::with_capacity(entry.fallbacks.len() + self.fallback.len());
        for candidate in candidates {
            match self.resolve_for_provider(candidate, plan_tier, provider) {
                Ok(resolved) => {
                    // 去重：清单里两条边指向同一个候选没有意义，只跑一次。
                    if resolved.key != primary.key
                        && !fallbacks.iter().any(|kept| kept.key == resolved.key)
                    {
                        fallbacks.push(resolved);
                    }
                }
                Err(err) => tracing::warn!(
                    model = %key,
                    candidate = %candidate,
                    reason = err.reason(),
                    error = %err,
                    "降级候选当前不可用，跳过（不影响主模型与其它候选）"
                ),
            }
        }
        Ok(ResolvedChain { primary, fallbacks })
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

    /// 前端模型接入页的 provider 目录：`models.json` 的 `providers` 段逐条生成。
    ///
    /// - 不按套餐过滤：添加 key 与套餐无关；
    /// - 不在任何 provider 里的模型不会被编成条目；
    /// - 订阅组（`coding_plan`）只有清单里配了这种接入方式才出现，本部署没有就
    ///   不返回假条目（issue #241 的产品决定：隐藏未启用的组）；
    /// - 按 provider 名排序，响应稳定、测试可断言。
    ///
    /// 只暴露部署事实：`api_key_env` 与密钥永不出现。
    #[must_use]
    pub fn provider_catalog(&self) -> Vec<ProviderCatalogEntry> {
        self.providers
            .iter()
            .map(|(provider, entry)| provider_catalog_entry(provider, entry))
            .collect()
    }

    /// 前端 `key_candidates`：每个可 BYOK 的 provider 去哪里找用户保存的 key。
    ///
    /// 本部署的 `user_api_keys` 以 provider slug 为主键，没有跨 slug 共享，所以
    /// 精确匹配；`local` / `oauth` 不经过用户 key，不列。`byok_eligible: false`
    /// 的 provider 也不列——用户加不了它的 key。
    #[must_use]
    pub fn key_candidates(&self) -> BTreeMap<String, KeyCandidates> {
        let mut candidates = BTreeMap::new();
        for (provider, entry) in &self.providers {
            let access_type = inferred_access_type(provider, entry);
            if access_type.takes_a_key()
                && entry
                    .byok_eligible
                    .unwrap_or_else(|| access_type.default_byok_eligible())
            {
                let slug = vec![provider.clone()];
                candidates.insert(
                    provider.clone(),
                    KeyCandidates {
                        slugs: slug.clone(),
                        shared: slug,
                    },
                );
            }
        }
        candidates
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
        // issue #187：降级链的每条边都必须是**当下存在且可见**的 key。
        //
        // 一条指向不存在 key 的链路只会在主模型 429 的那一刻才暴露，那时运维已经
        // 不在现场了——所以坏链与「default 指向不存在的模型」同罪：**启动失败**。
        // 自引用 / 重复同理：它们只会让"切了几次"变成不可解释的数字。
        for entry in &self.models {
            let mut seen = std::collections::HashSet::with_capacity(entry.fallbacks.len());
            for fallback in &entry.fallbacks {
                if fallback == &entry.key {
                    return Err(CatalogError::Invalid(format!(
                        "模型 {} 的 fallbacks 指向自己",
                        entry.key
                    )));
                }
                if !seen.insert(fallback.as_str()) {
                    return Err(CatalogError::Invalid(format!(
                        "模型 {} 的 fallbacks 重复: {}",
                        entry.key, fallback
                    )));
                }
                match self
                    .models
                    .iter()
                    .find(|candidate| &candidate.key == fallback)
                {
                    Some(candidate) if candidate.visible => {}
                    Some(_) => {
                        return Err(CatalogError::Invalid(format!(
                            "模型 {} 的 fallbacks 指向不可见的模型: {}",
                            entry.key, fallback
                        )));
                    }
                    None => {
                        return Err(CatalogError::Invalid(format!(
                            "模型 {} 的 fallbacks 指向不存在的模型: {}",
                            entry.key, fallback
                        )));
                    }
                }
            }
        }
        if !self.default.is_empty() {
            self.validate_model_ref("default", &self.default)?;
        }
        // issue #244：角色与部署级降级链和 `default` 同罪——指向不存在 / 不可见的
        // key 只在功能真正被用到时才暴露（标题生成、压缩、抓取、429 切换），
        // 那时运维早已不在现场。空白 = 没配置，走回退规则（见 `role_key`）。
        for (field, value) in [
            ("background", &self.background),
            ("compaction", &self.compaction),
            ("fetch", &self.fetch),
        ] {
            if let Some(key) = non_empty(value) {
                self.validate_model_ref(field, key)?;
            }
        }
        let mut seen = std::collections::HashSet::with_capacity(self.fallback.len());
        for fallback in &self.fallback {
            if non_empty(fallback).is_none() {
                return Err(CatalogError::Invalid(
                    "部署级 fallback 列表包含空 key".to_owned(),
                ));
            }
            if !seen.insert(fallback.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "部署级 fallback 重复: {fallback}"
                )));
            }
            self.validate_model_ref("fallback", fallback)?;
        }
        self.validate_providers()
    }

    /// 某个引用字段（`default` / 角色 / `fallbacks`）必须指向**存在且可见**的模型。
    fn validate_model_ref(&self, field: &str, key: &str) -> Result<(), CatalogError> {
        match self.models.iter().find(|entry| entry.key == key) {
            Some(entry) if entry.visible => Ok(()),
            Some(_) => Err(CatalogError::Invalid(format!(
                "{field} 指向不可见的模型: {key}"
            ))),
            None => Err(CatalogError::Invalid(format!(
                "{field} 指向不存在的模型: {key}"
            ))),
        }
    }

    /// provider 段校验（issue #244）。
    ///
    /// - 模型引用的 provider 必须存在；
    /// - `base_url` 非空时必须是 `http(s)://host…`（空 = provider 未配置：
    ///   只有 WARN，保留 `/keys/test` 的 `provider_unconfigured` 运行期语义）；
    /// - 非 local / 非 replay 的 provider 必须有非空 `api_key_env`；
    ///   这里只校验**变量名**，不要求密钥已设置——密钥缺失仍是运行期的
    ///   `available: false` / `key_missing`（契约 §5）。
    fn validate_providers(&self) -> Result<(), CatalogError> {
        for entry in &self.models {
            if !self.providers.contains_key(&entry.provider) {
                return Err(CatalogError::Invalid(format!(
                    "模型 {} 指向不存在的 provider: {}",
                    entry.key, entry.provider
                )));
            }
        }
        for (name, provider) in &self.providers {
            if name == LOCAL_PROVIDER {
                continue;
            }
            if !replay_mode() && provider.api_key_env.trim().is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "provider {name} 的 api_key_env 为空"
                )));
            }
            let base_url = provider.base_url.trim();
            if base_url.is_empty() {
                tracing::warn!(
                    provider = %name,
                    "provider 未配置 base_url；该 provider 运行期不可用（/keys/test 返回 provider_unconfigured）"
                );
                continue;
            }
            let rest = base_url
                .strip_prefix("https://")
                .or_else(|| base_url.strip_prefix("http://"));
            let Some(rest) = rest else {
                return Err(CatalogError::Invalid(format!(
                    "provider {name} 的 base_url 必须是 http(s) URL: {}",
                    provider.base_url
                )));
            };
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if host.is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "provider {name} 的 base_url 缺少主机名: {}",
                    provider.base_url
                )));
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
                build_model(&config)?
            }
            ProviderKind::AnthropicCompat => {
                let config = AnthropicCompatConfig::new(
                    resolved.base_url.clone(),
                    resolved.api_key.clone(),
                    resolved.model_id.clone(),
                );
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

    /// issue #187：带降级链的清单。`backup` 同 provider；`cloud-model` 在另一个
    /// provider 上且**没有密钥**（解析时按"候选不可用"跳过）。
    fn chained() -> ModelCatalog {
        ModelCatalog::from_json(
            r#"
            {
              "default": "primary",
              "models": [
                {"key":"primary","display_name":"Primary","provider":"local",
                 "model_id":"primary","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[],
                 "fallbacks":["backup","cloud-model"]},
                {"key":"backup","display_name":"Backup","provider":"local",
                 "model_id":"backup","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]},
                {"key":"cloud-model","display_name":"Cloud","provider":"cloud",
                 "model_id":"cloud-model","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]},
                {"key":"hidden","display_name":"Hidden","provider":"local",
                 "model_id":"hidden","tier":0,"visible":false,
                 "context_window":128000,"reasoning_efforts":[]}
              ],
              "providers": {
                "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
                "cloud": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_TEST_KEY_DEFINITELY_NOT_SET"}
              }
            }
            "#,
        )
        .expect("测试清单合法")
    }

    /// 主模型在前、候选按清单顺序；重复的候选只留一次。
    #[test]
    fn resolve_chain_keeps_manifest_order_and_dedupes() {
        let chain = chained()
            .resolve_chain("primary", 0, None)
            .expect("主模型可解析");
        assert_eq!(chain.primary.key, "primary");
        let keys: Vec<&str> = chain.fallbacks.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["backup"],
            "没配密钥的候选要跳过，而不是让整条链失败"
        );

        // 没有 fallbacks 的模型：链只有自己。
        let solo = chained().resolve_chain("backup", 0, None).expect("解析");
        assert!(solo.fallbacks.is_empty());
    }

    /// 主模型的失败语义不变：套餐不够 / provider 约束冲突照旧报错。
    #[test]
    fn resolve_chain_keeps_the_primary_error_surface() {
        assert!(matches!(
            chained().resolve_chain("primary", 0, Some("cloud")),
            Err(CatalogError::ProviderUnavailable { .. })
        ));
        assert!(matches!(
            chained().resolve_chain("nope", 0, None),
            Err(CatalogError::UnknownModel(_))
        ));
    }

    /// 坏链 = 加载失败（`apps/server` 启动时就用 `load_strict` 拿到这个错误）。
    #[test]
    fn invalid_fallback_edges_are_rejected() {
        let dangling = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[],
             "fallbacks":["missing"]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"X"}}
        }"#;
        assert!(
            ModelCatalog::from_json(dangling).is_err(),
            "指向不存在的 key 必须报错"
        );

        let self_ref = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[],
             "fallbacks":["a"]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"X"}}
        }"#;
        assert!(ModelCatalog::from_json(self_ref).is_err(), "自引用必须报错");

        let duplicate = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[],
             "fallbacks":["b","b"]},
            {"key":"b","display_name":"B","provider":"local","model_id":"b","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"X"}}
        }"#;
        assert!(
            ModelCatalog::from_json(duplicate).is_err(),
            "重复候选必须报错"
        );

        let invisible = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[],
             "fallbacks":["gone"]},
            {"key":"gone","display_name":"Gone","provider":"local","model_id":"gone","tier":0,
             "visible":false,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"X"}}
        }"#;
        assert!(
            ModelCatalog::from_json(invisible).is_err(),
            "指向不可见模型必须报错（前端选不到它，链也不该偷偷跑它）"
        );
    }

    /// `kind` 决定适配器家族：缺省是 OpenAI 兼容（旧清单不用改一个字）。
    ///
    /// 用 `local` provider 断言是为了绕开密钥检查（`local` 不需要 key）；协议形状
    /// 与 provider 名无关，`kind` 才是唯一开关。
    #[test]
    fn provider_kind_defaults_to_openai_and_can_be_anthropic() {
        let plain = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"X"}}
        }"#;
        assert_eq!(
            ModelCatalog::from_json(plain)
                .expect("旧清单必须继续合法")
                .resolve("a")
                .expect("解析")
                .kind,
            ProviderKind::OpenAiCompat,
            "不写 kind 的旧清单落到 OpenAI 兼容"
        );

        let claude = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"local","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"https://api.anthropic.com",
                                  "api_key_env":"X","kind":"anthropic_compat"}}
        }"#;
        assert_eq!(
            ModelCatalog::from_json(claude)
                .expect("清单合法")
                .resolve("a")
                .expect("解析")
                .kind,
            ProviderKind::AnthropicCompat
        );
    }

    #[test]
    fn resolve_rejects_locked_model_before_key_check() {
        assert!(matches!(
            catalog().resolve_for("premium", 0),
            Err(CatalogError::Locked { tier: 3, plan: 0 })
        ));
    }

    /// issue #244：角色清单。`primary` 是主模型；`slow` 只用于角色；
    /// `hidden` 不可见，用来验证角色引用也遵守可见性。
    fn role_catalog(roles: &str) -> ModelCatalog {
        ModelCatalog::from_json(&format!(
            r#"{{
              "default": "primary",
              {roles}
              "models": [
                {{"key":"primary","display_name":"Primary","provider":"local",
                 "model_id":"primary","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]}},
                {{"key":"slow","display_name":"Slow","provider":"local",
                 "model_id":"slow","tier":0,"visible":true,
                 "context_window":128000,"reasoning_efforts":[]}},
                {{"key":"hidden","display_name":"Hidden","provider":"local",
                 "model_id":"hidden","tier":0,"visible":false,
                 "context_window":128000,"reasoning_efforts":[]}}
              ],
              "providers": {{"local": {{"base_url":"","api_key_env":"UNUSED"}}}}
            }}"#
        ))
        .expect("角色测试清单合法")
    }

    /// 角色为空时按前端占位文案的规则回退：
    /// background / compaction 跟随主模型，fetch 跟随 background。
    #[test]
    fn roles_fall_back_to_default_and_background() {
        let catalog = role_catalog("");
        assert_eq!(catalog.background_key(), "primary");
        assert_eq!(catalog.compaction_key(), "primary");
        assert_eq!(catalog.fetch_key(), "primary");
        assert_eq!(catalog.role_key(ModelRole::Default), "primary");

        // background 显式配置后：compaction 仍跟随主模型，fetch 跟随 background。
        let catalog = role_catalog(r#""background": "slow","#);
        assert_eq!(catalog.background_key(), "slow");
        assert_eq!(catalog.compaction_key(), "primary");
        assert_eq!(catalog.fetch_key(), "slow");

        // 三个角色都显式配置：各取各的。
        let catalog =
            role_catalog(r#""background": "slow","compaction": "primary","fetch": "slow","#);
        assert_eq!(catalog.background_key(), "slow");
        assert_eq!(catalog.compaction_key(), "primary");
        assert_eq!(catalog.fetch_key(), "slow");

        let defaults = catalog.role_defaults();
        assert_eq!(defaults.background_model, "slow");
        assert_eq!(defaults.compaction_model, "primary");
        assert_eq!(defaults.fetch_model, "slow");
    }

    /// 空白角色 = 没配置（与省略等价），不会被当成一个空 key 去解析。
    #[test]
    fn blank_roles_use_the_fallback_rules() {
        let catalog = role_catalog(r#""background": "  ","compaction": "","fetch": "\t","#);
        assert_eq!(catalog.background_key(), "primary");
        assert_eq!(catalog.compaction_key(), "primary");
        assert_eq!(catalog.fetch_key(), "primary");
    }

    /// 角色 / 部署级 fallback 指向不存在或不可见的 key = 加载失败（启动失败）。
    #[test]
    fn invalid_role_and_deployment_fallback_refs_are_rejected() {
        for roles in [
            r#""background": "missing","#,
            r#""compaction": "missing","#,
            r#""fetch": "missing","#,
            r#""background": "hidden","#,
            r#""fallback": ["missing"],"#,
            r#""fallback": ["hidden"],"#,
        ] {
            let err = ModelCatalog::from_json(&format!(
                r#"{{
                  "default": "primary",
                  {roles}
                  "models": [
                    {{"key":"primary","display_name":"Primary","provider":"local",
                     "model_id":"primary","tier":0,"visible":true,
                     "context_window":128000,"reasoning_efforts":[]}},
                    {{"key":"hidden","display_name":"Hidden","provider":"local",
                     "model_id":"hidden","tier":0,"visible":false,
                     "context_window":128000,"reasoning_efforts":[]}}
                  ],
                  "providers": {{"local": {{"base_url":"","api_key_env":"UNUSED"}}}}
                }}"#
            ))
            .expect_err("非法引用必须加载失败");
            assert!(matches!(err, CatalogError::Invalid(_)), "实际: {err:?}");
        }
    }

    /// 部署级 fallback 去重；运行时追加在模型自己的 fallbacks 之后。
    #[test]
    fn deployment_fallback_is_deduped_and_appended_after_model_fallbacks() {
        let raw = r#"
        {
          "default": "primary",
          "fallback": ["backup", "mid", "primary", "backup"],
          "models": [
            {"key":"primary","display_name":"Primary","provider":"local",
             "model_id":"primary","tier":0,"visible":true,
             "context_window":128000,"reasoning_efforts":[],
             "fallbacks":["mid"]},
            {"key":"mid","display_name":"Mid","provider":"local",
             "model_id":"mid","tier":0,"visible":true,
             "context_window":128000,"reasoning_efforts":[]},
            {"key":"backup","display_name":"Backup","provider":"local",
             "model_id":"backup","tier":0,"visible":true,
             "context_window":128000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"UNUSED"}}
        }"#;
        assert!(
            ModelCatalog::from_json(raw).is_err(),
            "部署级 fallback 重复也必须加载失败"
        );

        let deduped = raw.replace(
            r#""backup", "mid", "primary", "backup""#,
            r#""backup", "mid", "primary""#,
        );
        let catalog = ModelCatalog::from_json(&deduped).expect("清单合法");
        let chain = catalog
            .resolve_chain("primary", 0, None)
            .expect("主模型可解析");
        let keys: Vec<&str> = chain.fallbacks.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["mid", "backup"],
            "模型自己的候选在前，部署级候选去重后追加，主模型自己跳过"
        );

        // 角色解析走同一条链：background 跟随主模型时也带部署级候选。
        let chain = catalog
            .resolve_role_chain(ModelRole::Background, 0, None)
            .expect("角色可解析");
        assert_eq!(chain.primary.key, "primary");
        assert_eq!(chain.fallbacks.len(), 2);
    }

    /// provider 校验：模型必须引用已配置的 provider；base_url 非空时只接受
    /// http(s)；非 local 的 api_key_env 不能为空。
    #[test]
    fn invalid_provider_config_is_rejected_at_load_time() {
        let missing_provider = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"nope","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"local": {"base_url":"","api_key_env":"UNUSED"}}
        }"#;
        assert!(
            ModelCatalog::from_json(missing_provider).is_err(),
            "模型引用不存在的 provider 必须加载失败"
        );

        let bad_url = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"cloud","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"cloud": {"base_url":"file:///etc/passwd","api_key_env":"X"}}
        }"#;
        assert!(
            ModelCatalog::from_json(bad_url).is_err(),
            "base_url 只接受 http(s)"
        );

        let empty_key_env = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"cloud","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"cloud": {"base_url":"https://example.invalid/v1","api_key_env":" "}}
        }"#;
        assert!(
            ModelCatalog::from_json(empty_key_env).is_err(),
            "非 local provider 必须有 api_key_env 变量名"
        );
    }

    /// 空 base_url 仍是"provider 未配置"（运行期 503 / key_missing），不是启动失败；
    /// 这是原有 `/keys/test` 语义，不能因为 #244 的校验把它变成启动错误。
    #[test]
    fn empty_provider_base_url_stays_a_runtime_error() {
        let raw = r#"
        {
          "default": "a",
          "models": [
            {"key":"a","display_name":"A","provider":"cloud","model_id":"a","tier":0,
             "visible":true,"context_window":1000,"reasoning_efforts":[]}
          ],
          "providers": {"cloud": {"base_url":"","api_key_env":"ROOSTBOT_TEST_MISSING"}}
        }"#;
        let catalog = ModelCatalog::from_json(raw).expect("空 base_url 允许加载");
        assert!(matches!(
            catalog.resolve("a"),
            Err(CatalogError::KeyMissing(env)) if env == "ROOSTBOT_TEST_MISSING"
        ));
    }

    /// issue #241：provider 目录由清单生成，缺省值可推断，密钥变量名不出现。
    #[test]
    fn provider_catalog_comes_from_the_manifest_with_defaults() {
        let catalog = ModelCatalog::from_json(
            r#"
            {
              "default": "echo",
              "models": [
                {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
                 "tier":0,"context_window":1000},
                {"key":"chat","display_name":"Chat","provider":"deepseek","model_id":"deepseek-chat",
                 "tier":0,"context_window":1000}
              ],
              "providers": {
                "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
                "deepseek": {"display_name":"DeepSeek","base_url":"https://internal.invalid/v1",
                             "client_base_url":"https://api.deepseek.com/v1",
                             "api_key_env":"ROOSTBOT_DEEPSEEK_API_KEY","region":"intl"}
              }
            }
            "#,
        )
        .expect("清单合法");

        let entries = catalog.provider_catalog();
        let providers: Vec<&str> = entries
            .iter()
            .map(|entry| entry.provider.as_str())
            .collect();
        assert_eq!(providers, vec!["deepseek", "local"], "按 provider 名排序");

        let deepseek = entries
            .iter()
            .find(|entry| entry.provider == "deepseek")
            .expect("目录里必须有 deepseek");
        assert_eq!(deepseek.display_name, "DeepSeek");
        assert_eq!(deepseek.access_type, ProviderAccessType::ApiKey);
        assert_eq!(deepseek.brand_key, "deepseek");
        assert!(deepseek.byok_eligible);
        assert_eq!(deepseek.region.as_deref(), Some("intl"));
        assert_eq!(deepseek.sdk.as_deref(), Some("openai"), "kind 推断协议名");
        assert_eq!(
            deepseek.base_url.as_deref(),
            Some("https://api.deepseek.com/v1"),
            "只透传显式声明的客户端地址"
        );
        assert!(deepseek.dynamic_models.is_none());

        let local = entries
            .iter()
            .find(|entry| entry.provider == "local")
            .expect("目录里必须有 local");
        assert_eq!(local.display_name, "local", "没写展示名就用 provider 名");
        assert_eq!(local.access_type, ProviderAccessType::Local);
        assert!(!local.byok_eligible);
        assert!(local.base_url.is_none(), "local 的占位地址不递到前端");
        assert!(local.dynamic_models.is_none(), "没写就不编造动态模型能力");
        // 密钥变量名、服务端连接地址都不出现在目录里。
        let serialized = serde_json::to_string(&entries).expect("目录可序列化");
        assert!(!serialized.contains("ROOSTBOT_"), "{serialized}");
        assert!(!serialized.contains("internal.invalid"), "{serialized}");
        assert!(!serialized.contains("localhost:0"), "{serialized}");
    }

    /// issue #241：key_candidates 只列可 BYOK 的 provider，精确 slug。
    #[test]
    fn key_candidates_are_exact_slugs_for_byok_providers() {
        let catalog = ModelCatalog::from_json(
            r#"
            {
              "default": "a",
              "models": [{"key":"a","display_name":"A","provider":"local","model_id":"a",
                          "tier":0,"context_window":1000}],
              "providers": {
                "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
                "deepseek": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_DEEPSEEK_KEY"},
                "zhipu-plan": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_ZHIPU_KEY",
                                "access_type":"coding_plan","group":"zhipu"},
                "claude": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_CLAUDE_KEY",
                           "access_type":"oauth"},
                "operator": {"base_url":"https://example.invalid/v1","api_key_env":"ROOSTBOT_OPERATOR_KEY",
                             "byok_eligible":false}
              }
            }
            "#,
        )
        .expect("清单合法");

        let candidates = catalog.key_candidates();
        let providers: Vec<&str> = candidates.keys().map(String::as_str).collect();
        assert_eq!(
            providers,
            vec!["deepseek", "zhipu-plan"],
            "local / oauth / byok_eligible:false 都不进 key_candidates"
        );
        for provider in ["deepseek", "zhipu-plan"] {
            let entry = &candidates[provider];
            assert_eq!(entry.slugs, vec![provider]);
            assert_eq!(entry.shared, vec![provider], "本部署没有跨 slug 共享");
        }

        // 订阅组：coding_plan 照样进目录与 key_candidates，分组信息透传。
        let plan = catalog
            .provider_catalog()
            .into_iter()
            .find(|entry| entry.provider == "zhipu-plan")
            .expect("coding_plan provider 也要出现在目录里");
        assert_eq!(plan.access_type, ProviderAccessType::CodingPlan);
        assert_eq!(plan.group.as_deref(), Some("zhipu"));
        assert!(plan.byok_eligible);

        // serde 的 snake_case 会把 OAuth 变成 o_auth；契约里必须是 oauth。
        let oauth = catalog
            .provider_catalog()
            .into_iter()
            .find(|entry| entry.provider == "claude")
            .expect("oauth provider 也要出现在目录里");
        assert_eq!(oauth.access_type, ProviderAccessType::OAuth);
        assert_eq!(
            serde_json::to_value(&oauth).expect("目录条目可序列化")["access_type"],
            serde_json::json!("oauth")
        );
    }
}

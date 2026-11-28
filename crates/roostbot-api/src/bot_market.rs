//! 内置 Bot 市场：**目录是代码**，安装是把模板复制成用户工作区里的一条 bot。
//!
//! 对齐 dsalpha `src/server/services/bot_market/`：
//! - `assets/bot-market/catalog.json` 用 `include_str!` 编进二进制，同一个 build
//!   的所有部署提供同一份目录，**不依赖 `ROOSTBOT_MARKET_BASE_URL`**；
//! - 加载时校验（slug 唯一、category 必须在 categories 里、persona 非空），坏目录
//!   在启动 / 第一次读取时炸，而不是等第一次安装；
//! - 安装 = 复制 persona / tools / skills 到**新 bot**，目录之后再改也不回写副本；
//! - **工具名映射**（issue #60）：目录里的 `tools` 是 dsalpha 旧名，安装时经
//!   [`crate::bot_tool_names::map_catalog_tools`] 映射成本部署 registry 的名字；
//!   映射不上的进 `dropped_tools`，全空则写空 allow（= 全部工具）。存量 Bot 行由
//!   启动时的一次性修复（[`crate::bot_tool_names::repair_installed_bots`]）处理；
//! - 工作区自己的规则不变：20 个 bot 上限、名字冲突加 ` 2`/` 3`… 后缀、Home 不可装。
//!
//! 列表只读卡片文本（name / summary / tags），不把 20 KB 的 persona 塞进网格；
//! 详情才回 persona / tools / skills。`installs` 只含**当前用户**的位置。

use std::collections::HashSet;
use std::sync::OnceLock;

use roostbot_core::WorkspaceId;
use roostbot_core::text::casefold;
use roostbot_store::NewBotMarketInstall;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::bot_resolver::is_home_workspace;
use crate::bots_service::{self, BotDraft};
use crate::error::bot::BotError;
use crate::error::bot_market::BotMarketError;
use crate::state::AppState;

/// 编译进来的目录。路径相对于 crate 的 `CARGO_MANIFEST_DIR`，不受工作目录影响。
pub const CATALOG_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/bot-market/catalog.json"
));

/// 每个工作区的 bot 上限（与 dsalpha 一致；Home 另有 CoS，所以不算在可装范围里）。
pub const MAX_WORKSPACE_BOTS: usize = 20;
/// 名字冲突时最多尝试几个候选（`base`、`base 2` … `base 6`）。
pub const MAX_NAME_ATTEMPTS: usize = 6;
/// 与 `bots_service::normalize_name` 的上限一致；超出部分截断后再加后缀。
pub const MAX_NAME_CHARS: usize = 120;
/// 数工作区里的 bot 时的扫描上限：全局上限是 20，这里留足余量。
const BOT_SCAN_LIMIT: usize = 1_000;

// ------------------------------------------------------------------ 目录

/// 目录里的一行模板。字段与 dsalpha `models/bot_market.py::CatalogBot` 对齐。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogBot {
    pub slug: String,
    pub name: String,
    pub summary: String,
    #[serde(default)]
    pub description: String,
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default)]
    pub featured: bool,
    pub version: String,
    pub template: BotTemplate,
}

fn default_icon() -> String {
    "🤖".to_owned()
}

/// 可复制的那一半：persona + 工具面。安装时整份写进新 Bot 行。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotTemplate {
    pub persona: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    pub tools_allow: Vec<String>,
    #[serde(default)]
    pub tools_deny: Vec<String>,
    #[serde(default = "default_approval")]
    pub approval: String,
    #[serde(default = "default_memory_scopes")]
    pub memory_scopes: Vec<String>,
}

fn default_approval() -> String {
    "ask".to_owned()
}

fn default_memory_scopes() -> Vec<String> {
    vec!["workspace".to_owned()]
}

/// 分类 chip：`id` 是过滤器，`label` 是展示名（按请求的 Accept-Language 选）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogCategory {
    pub id: String,
    pub label: CategoryLabels,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryLabels {
    pub zh: String,
    pub en: String,
}

/// 整个内置目录。`load` 解析 + 校验，`shared` 进程内只做一次。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub catalog_version: String,
    pub categories: Vec<CatalogCategory>,
    pub bots: Vec<CatalogBot>,
}

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("内置 Bot 目录不是合法 JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("内置 Bot 目录校验失败: {0}")]
    Invalid(String),
}

impl Catalog {
    /// 解析编进二进制的目录并完成校验。
    pub fn load() -> Result<Self, CatalogError> {
        Self::from_json(CATALOG_JSON)
    }

    /// 解析任意一份目录 JSON。测试用它制造坏目录；生产只走 [`Self::load`]。
    pub fn from_json(raw: &str) -> Result<Self, CatalogError> {
        let catalog: Self = serde_json::from_str(raw)?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// 进程内共享的一份目录。并发首次读取只会解析一次。
    pub fn shared() -> Result<&'static Self, CatalogError> {
        static SHARED: OnceLock<Catalog> = OnceLock::new();
        if let Some(catalog) = SHARED.get() {
            return Ok(catalog);
        }
        let catalog = Self::load()?;
        let _ = SHARED.set(catalog);
        SHARED
            .get()
            .ok_or_else(|| CatalogError::Invalid("目录缓存初始化失败".to_owned()))
    }

    fn validate(&self) -> Result<(), CatalogError> {
        if self.catalog_version.trim().is_empty() {
            return Err(CatalogError::Invalid("catalog_version 为空".to_owned()));
        }
        if self.categories.is_empty() {
            return Err(CatalogError::Invalid("categories 为空".to_owned()));
        }
        if self.bots.is_empty() {
            return Err(CatalogError::Invalid("bots 为空".to_owned()));
        }

        let mut category_ids = HashSet::new();
        for category in &self.categories {
            if category.id.trim().is_empty() {
                return Err(CatalogError::Invalid("category id 为空".to_owned()));
            }
            if category.label.zh.trim().is_empty() || category.label.en.trim().is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "分类 {} 缺少 zh/en label",
                    category.id
                )));
            }
            if !category_ids.insert(category.id.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "分类 id 重复: {}",
                    category.id
                )));
            }
        }

        let mut slugs = HashSet::new();
        for bot in &self.bots {
            if bot.slug.trim().is_empty() {
                return Err(CatalogError::Invalid("模板 slug 为空".to_owned()));
            }
            if !slugs.insert(bot.slug.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "模板 slug 重复: {}",
                    bot.slug
                )));
            }
            if !category_ids.contains(bot.category.as_str()) {
                return Err(CatalogError::Invalid(format!(
                    "模板 {} 的 category 不在 categories 里: {}",
                    bot.slug, bot.category
                )));
            }
            if bot.template.persona.trim().is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "模板 {} 的 template.persona 为空",
                    bot.slug
                )));
            }
            if bot.template.tools_allow.is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "模板 {} 的 template.tools_allow 为空（空 = 全部工具）",
                    bot.slug
                )));
            }
            if bot.version.trim().is_empty() {
                return Err(CatalogError::Invalid(format!(
                    "模板 {} 的 version 为空",
                    bot.slug
                )));
            }
        }
        Ok(())
    }

    /// 按 slug 找模板；`slug` 两端空白会被忽略（路径参数不会带，但工具侧可能）。
    #[must_use]
    pub fn find(&self, slug: &str) -> Option<&CatalogBot> {
        let wanted = slug.trim();
        if wanted.is_empty() {
            return None;
        }
        self.bots.iter().find(|bot| bot.slug == wanted)
    }

    /// 网格卡片：不携带 persona / tools / installs。
    #[must_use]
    pub fn card(&self, slug: &str, installed: bool) -> Option<MarketBotCard> {
        self.find(slug).map(|bot| MarketBotCard {
            slug: bot.slug.clone(),
            name: bot.name.clone(),
            icon: bot.icon.clone(),
            summary: bot.summary.clone(),
            category: bot.category.clone(),
            tags: bot.tags.clone(),
            version: bot.version.clone(),
            featured: bot.featured,
            installed,
        })
    }

    /// 详情页：persona 是公开的（市场免费），`installs` 由调用方按当前用户填。
    #[must_use]
    pub fn detail(
        &self,
        slug: &str,
        installs: Vec<MarketInstallLocation>,
    ) -> Option<MarketBotDetail> {
        self.find(slug).map(|bot| MarketBotDetail {
            slug: bot.slug.clone(),
            name: bot.name.clone(),
            icon: bot.icon.clone(),
            summary: bot.summary.clone(),
            description: bot.description.clone(),
            category: bot.category.clone(),
            tags: bot.tags.clone(),
            version: bot.version.clone(),
            featured: bot.featured,
            persona: bot.template.persona.clone(),
            // 详情页展示的是**安装后会得到的**工具面：目录里保留 dsalpha 旧名
            // （见 `bot_tool_names` 的模块文档），这里映射成本部署的名字。
            tools: crate::bot_tool_names::map_catalog_tools(&bot.template.tools_allow).tools,
            skills: bot.template.skills.clone(),
            installs,
        })
    }

    /// 过滤后的网格卡片。`q` 匹配 name / summary / tags（大小写不敏感），
    /// `category` 精确匹配；空 `q` / `None` 表示不过滤。featured 稳定排前面。
    #[must_use]
    pub fn list(
        &self,
        q: &str,
        category: Option<&str>,
        installed: &HashSet<String>,
    ) -> Vec<MarketBotCard> {
        let query = casefold(q.trim());
        let mut cards: Vec<MarketBotCard> = self
            .bots
            .iter()
            .filter(|bot| category.is_none_or(|wanted| bot.category == wanted))
            .filter(|bot| {
                if query.is_empty() {
                    return true;
                }
                let mut haystack = vec![bot.name.as_str(), bot.summary.as_str()];
                haystack.extend(bot.tags.iter().map(String::as_str));
                casefold(&haystack.join(" ")).contains(&query)
            })
            .map(|bot| MarketBotCard {
                slug: bot.slug.clone(),
                name: bot.name.clone(),
                icon: bot.icon.clone(),
                summary: bot.summary.clone(),
                category: bot.category.clone(),
                tags: bot.tags.clone(),
                version: bot.version.clone(),
                featured: bot.featured,
                installed: installed.contains(&bot.slug),
            })
            .collect();
        cards.sort_by_key(|card| !card.featured);
        cards
    }

    /// 分类 chip。`locale` 取 `"zh"` / `"en"`，未知语言退回英文（与 dsalpha 一致）。
    #[must_use]
    pub fn categories(&self, locale: &str) -> Vec<MarketCategory> {
        self.categories
            .iter()
            .map(|category| MarketCategory {
                id: category.id.clone(),
                label: if locale == "zh" {
                    category.label.zh.clone()
                } else {
                    category.label.en.clone()
                },
            })
            .collect()
    }
}

/// `Accept-Language` → `"zh"` / `"en"`。只用于分类 chip 的展示名，不参与过滤。
#[must_use]
pub fn resolve_locale(accept_language: Option<&str>) -> &'static str {
    match accept_language {
        Some(raw) if raw.trim().to_ascii_lowercase().starts_with("zh") => "zh",
        _ => "en",
    }
}

// ------------------------------------------------------------------ 线上面

/// 一个 filter chip。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketCategory {
    pub id: String,
    pub label: String,
}

/// 网格卡片（前端 `MarketBotCard`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketBotCard {
    pub slug: String,
    pub name: String,
    pub icon: String,
    pub summary: String,
    pub category: String,
    pub tags: Vec<String>,
    pub version: String,
    pub featured: bool,
    /// 当前用户至少装过一次这个模板。
    pub installed: bool,
}

/// `GET /api/v1/market/bots`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketBotList {
    pub bots: Vec<MarketBotCard>,
    pub categories: Vec<MarketCategory>,
}

/// 详情里的一个安装位置（前端 `MarketBotInstallRef`：只要工作区名和 bot id）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketInstallLocation {
    pub workspace_id: Uuid,
    pub workspace_name: String,
    pub bot_id: Uuid,
}

/// `GET /api/v1/market/bots/{slug}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketBotDetail {
    pub slug: String,
    pub name: String,
    pub icon: String,
    pub summary: String,
    pub description: String,
    pub category: String,
    pub tags: Vec<String>,
    pub version: String,
    pub featured: bool,
    pub persona: String,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
    pub installs: Vec<MarketInstallLocation>,
}

/// 安装结果里的 bot 摘要（前端 `MarketInstallResult.bot`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketInstalledBot {
    pub bot_id: Uuid,
    pub name: String,
    pub workspace_id: Uuid,
}

/// `POST /api/v1/market/bots/{slug}/install` 的 201 响应。
///
/// `dropped_tools` / `warnings` 是 issue #60 的观察面：目录里的 dsalpha 旧名
/// 无法映射时，安装**不会**把它们写进 Bot 行，而是在这里报出来。两个字段都
/// `skip_serializing_if`，旧的消费方看到的形状不变。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketInstallResult {
    pub install_id: Uuid,
    pub bot: MarketInstalledBot,
    /// 目录里有、但本部署 registry 没有（且没有映射）的工具名。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_tools: Vec<String>,
    /// 需要人注意的兜底（目前只有"映射后为空 → 全量工具"）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `GET /api/v1/market/me/installs` 的一行（前端 `MarketInstall`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketInstallRecord {
    pub install_id: Uuid,
    pub slug: String,
    /// 模板**当前**的名字（从目录解析）；目录里删掉了就退回 slug。
    pub name: String,
    pub version: String,
    pub workspace_id: Uuid,
    pub workspace_name: String,
    pub bot_id: Uuid,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketInstalls {
    pub installs: Vec<MarketInstallRecord>,
}

// ------------------------------------------------------------------ 安装

/// 名字候选：`base`、`base 2` … `base 6`；按**字符**截断到 120。
fn name_candidate(base: &str, attempt: usize) -> String {
    if attempt <= 1 {
        return base.chars().take(MAX_NAME_CHARS).collect();
    }
    let suffix = format!(" {attempt}");
    let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
    let head: String = base.chars().take(room).collect();
    format!("{head}{suffix}")
}

fn is_name_conflict(err: &BotError) -> bool {
    matches!(
        err,
        BotError::Conflict(detail)
            if detail.get("code").and_then(Value::as_str) == Some("conflict")
    )
}

async fn bots_in_workspace(
    state: &AppState,
    user_id: &str,
    workspace_id: Uuid,
) -> Result<usize, BotMarketError> {
    let bots = state
        .stores
        .bots
        .list_bots(user_id, BOT_SCAN_LIMIT)
        .await
        .map_err(BotError::from)?;
    Ok(bots
        .iter()
        .filter(|bot| bot.workspace_id == Some(workspace_id))
        .count())
}

/// 把模板装进 `workspace_id`。调用方已完成鉴权；这里只做归属 + 工作区规则。
///
/// 顺序（每一步失败都不留下新 bot）：
/// 1. 找模板（404）；
/// 2. 工作区存在且属于该用户（404）；
/// 3. Home（400 `market_home_workspace`）；
/// 4. 工作区已有 20 个 bot（409 `market_workspace_full`）；
/// 5. 把模板的 dsalpha 旧工具名映射成本部署 registry 名；映射不上的进响应
///    的 `dropped_tools`，映射后为空则写空 allow（= 全部工具）并告警；
/// 6. 依次尝试 `name`、`name 2`…`name 6`，都用现有 `BotStore` 建（校验不绕过）；
/// 7. 建成功后写 journal（append-only；失败只留 bot，不留安装历史）。
pub async fn install(
    state: &AppState,
    user_id: &str,
    workspace_id: Uuid,
    slug: &str,
    name: Option<&str>,
) -> Result<MarketInstallResult, BotMarketError> {
    let catalog = Catalog::shared().map_err(BotMarketError::catalog)?;
    let template = catalog.find(slug).ok_or(BotMarketError::TemplateNotFound)?;

    let workspace = state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(workspace_id))
        .await?
        .filter(|workspace| workspace.owner_id == user_id)
        .ok_or(BotMarketError::WorkspaceNotFound)?;
    if is_home_workspace(&workspace) {
        return Err(BotMarketError::HomeWorkspace);
    }

    if bots_in_workspace(state, user_id, workspace_id).await? >= MAX_WORKSPACE_BOTS {
        return Err(BotMarketError::WorkspaceFull {
            limit: MAX_WORKSPACE_BOTS,
        });
    }

    let requested = name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(template.name.as_str());

    // 目录里的 `tools` 是 dsalpha 旧名；安装时统一映射到当前 registry，并把
    // 映射不上的名字报给调用方（issue #60）。映射后为空 = 全量工具，绝不写
    // 一个"一个工具都不许"的白名单。
    let mapped = crate::bot_tool_names::map_catalog_tools(&template.template.tools_allow);
    if !mapped.dropped.is_empty() {
        tracing::warn!(
            slug = %template.slug,
            dropped = ?mapped.dropped,
            "Bot 模板里有本部署没有的工具名，安装时丢弃"
        );
    }
    let mut warnings = Vec::new();
    if mapped.fallback_all {
        warnings.push("模板里的工具名全部无法映射，已写空白名单（= 全部工具）".to_owned());
        tracing::warn!(
            slug = %template.slug,
            old = ?template.template.tools_allow,
            "映射后没有可用工具名，回退为全量工具"
        );
    }

    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let draft = BotDraft {
            name: name_candidate(requested, attempt),
            role: Some(roostbot_store::ROLE_ANALYST.to_owned()),
            runtime: None,
            model: template.template.model.clone(),
            workspace_id: Some(workspace.id.as_uuid().to_string()),
            persona: Some(template.template.persona.clone()),
            // 卡片的 emoji 变成 Bot 的脸；没有它安装出来的 Bot 都退化成字母标。
            avatar: Some(json!({ "kind": "emoji", "emoji": template.icon })),
            provider: None,
            skills: Some(template.template.skills.clone()),
            tools_allow: Some(mapped.tools.clone()),
            tools_deny: Some(template.template.tools_deny.clone()),
            approval: Some(template.template.approval.clone()),
            memory_scopes: Some(template.template.memory_scopes.clone()),
            status: None,
        };
        let bot = match bots_service::create(state, user_id, draft).await {
            Ok(bot) => bot,
            Err(err) if is_name_conflict(&err) => continue,
            Err(err) => return Err(err.into()),
        };

        let install_id = Uuid::now_v7();
        state
            .stores
            .bot_market
            .insert(NewBotMarketInstall {
                id: install_id,
                user_id: user_id.to_owned(),
                slug: template.slug.clone(),
                version: template.version.clone(),
                workspace_id,
                bot_id: bot.id,
            })
            .await?;
        return Ok(MarketInstallResult {
            install_id,
            bot: MarketInstalledBot {
                bot_id: bot.id,
                name: bot.name,
                workspace_id,
            },
            dropped_tools: mapped.dropped.clone(),
            warnings: warnings.clone(),
        });
    }
    Err(BotMarketError::NameTaken {
        name: requested.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use roostbot_core::{Env, Settings};
    use roostbot_protocol::Workspace;
    use roostbot_protocol::workspace::{WorkspaceAccess, WorkspaceStatus};
    use roostbot_store::{ApprovalMode, BotStatus, NewBot};

    use super::*;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            data_dir: std::env::temp_dir().join(format!("roostbot-market-{}", Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(crate::catalog::ModelCatalog::dev_echo()))
            .build()
    }

    async fn workspace(state: &AppState, owner: &str, name: &str) -> Workspace {
        state
            .stores
            .workspace
            .create(Workspace {
                id: WorkspaceId::now(),
                owner_id: owner.to_owned(),
                name: name.to_owned(),
                description: None,
                access: WorkspaceAccess::WorkspaceWrite,
                status: WorkspaceStatus::Ready,
                computer_id: None,
                root_path: String::new(),
                dir_name: format!("ws-{}", Uuid::now_v7()),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .expect("建工作区")
    }

    async fn seed_bot(state: &AppState, owner: &str, workspace: Uuid, name: &str) {
        state
            .stores
            .bots
            .create_bot(NewBot {
                id: Uuid::now_v7(),
                user_id: owner.to_owned(),
                workspace_id: Some(workspace),
                name: name.to_owned(),
                role: roostbot_store::ROLE_ANALYST.to_owned(),
                runtime: "harness".to_owned(),
                persona: String::new(),
                avatar: json!({}),
                provider: None,
                model: None,
                skills: Vec::new(),
                tools_allow: Vec::new(),
                tools_deny: Vec::new(),
                approval: ApprovalMode::Ask,
                memory_scopes: Vec::new(),
                status: BotStatus::Active,
                primary_thread_id: None,
                created_by: owner.to_owned(),
            })
            .await
            .expect("建 bot");
    }

    fn catalog() -> Catalog {
        Catalog::load().expect("内置目录必须合法")
    }

    // ---------------------------------------------------------------- 目录

    #[test]
    fn shipped_catalog_has_the_expected_templates_and_categories() {
        let catalog = catalog();
        assert_eq!(catalog.bots.len(), 71);
        assert_eq!(catalog.categories.len(), 6);
        assert_eq!(catalog.catalog_version, "1.1.0");
        assert_eq!(
            catalog
                .categories
                .iter()
                .map(|category| category.id.as_str())
                .collect::<Vec<_>>(),
            [
                "research", "earnings", "market", "event", "risk", "investor"
            ]
        );
    }

    #[test]
    fn catalog_slugs_are_unique_and_categories_are_known() {
        let catalog = catalog();
        let mut slugs = HashSet::new();
        for bot in &catalog.bots {
            assert!(slugs.insert(bot.slug.as_str()), "slug 重复: {}", bot.slug);
            assert!(
                catalog
                    .categories
                    .iter()
                    .any(|category| category.id == bot.category),
                "{} 的 category {} 不在 categories 里",
                bot.slug,
                bot.category
            );
            assert!(
                !bot.template.persona.trim().is_empty(),
                "{} persona 为空",
                bot.slug
            );
        }
    }

    #[test]
    fn malformed_json_is_an_error_not_an_empty_catalog() {
        let err = Catalog::from_json("{\"catalog_version\":").expect_err("坏 JSON");
        assert!(matches!(err, CatalogError::Json(_)));
    }

    #[test]
    fn validation_rejects_duplicate_slugs() {
        let mut raw: Value = serde_json::from_str(CATALOG_JSON).expect("目录 JSON");
        let first = raw["bots"][0].clone();
        raw["bots"].as_array_mut().expect("bots").push(first);
        let err = Catalog::from_json(&raw.to_string()).expect_err("slug 重复");
        assert!(matches!(err, CatalogError::Invalid(_)));
        assert!(err.to_string().contains("slug 重复"));
    }

    #[test]
    fn validation_rejects_unknown_categories() {
        let mut raw: Value = serde_json::from_str(CATALOG_JSON).expect("目录 JSON");
        raw["bots"][0]["category"] = json!("no-such-category");
        let err = Catalog::from_json(&raw.to_string()).expect_err("未知分类");
        assert!(matches!(err, CatalogError::Invalid(_)));
        assert!(err.to_string().contains("category"));
    }

    #[test]
    fn validation_rejects_empty_personas() {
        let mut raw: Value = serde_json::from_str(CATALOG_JSON).expect("目录 JSON");
        raw["bots"][0]["template"]["persona"] = json!("   ");
        let err = Catalog::from_json(&raw.to_string()).expect_err("空 persona");
        assert!(matches!(err, CatalogError::Invalid(_)));
        assert!(err.to_string().contains("persona"));
    }

    // ---------------------------------------------------------------- 列表

    #[test]
    fn list_without_filters_returns_all_cards_featured_first() {
        let catalog = catalog();
        let cards = catalog.list("", None, &HashSet::new());
        assert_eq!(cards.len(), 71);
        let first_unfeatured = cards
            .iter()
            .position(|card| !card.featured)
            .expect("有非 featured");
        assert!(cards[..first_unfeatured].iter().all(|card| card.featured));
        // 卡片不带 persona。
        assert_eq!(cards[0].slug, "a-share-researcher");
        assert!(
            !serde_json::to_string(&cards[0])
                .expect("序列化")
                .contains("persona")
        );
    }

    #[test]
    fn list_search_matches_name_summary_and_tags_case_insensitively() {
        let catalog = catalog();
        let by_name = catalog.list("A股研究员", None, &HashSet::new());
        assert!(by_name.iter().any(|card| card.slug == "a-share-researcher"));
        assert_eq!(by_name.len(), 1);

        let by_tag = catalog.list("基本面", None, &HashSet::new());
        assert!(by_tag.iter().any(|card| card.slug == "a-share-researcher"));
        assert!(!by_tag.is_empty());

        let by_summary = catalog.list("行情", None, &HashSet::new());
        assert!(!by_summary.is_empty());
    }

    #[test]
    fn list_category_filter_is_exact() {
        let catalog = catalog();
        let research = catalog.list("", Some("research"), &HashSet::new());
        assert!(!research.is_empty());
        assert!(research.iter().all(|card| card.category == "research"));
        let total = catalog
            .bots
            .iter()
            .filter(|bot| bot.category == "research")
            .count();
        assert_eq!(research.len(), total);
    }

    #[test]
    fn list_returns_empty_for_a_miss() {
        let catalog = catalog();
        assert!(
            catalog
                .list("no-such-bot-anywhere", None, &HashSet::new())
                .is_empty()
        );
        assert!(
            catalog
                .list("", Some("no-such-category"), &HashSet::new())
                .is_empty()
        );
    }

    #[test]
    fn list_flags_installed_templates() {
        let catalog = catalog();
        let installed: HashSet<String> = ["a-share-researcher".to_owned()].into_iter().collect();
        let cards = catalog.list("", None, &installed);
        let card = cards
            .iter()
            .find(|card| card.slug == "a-share-researcher")
            .expect("卡片");
        assert!(card.installed);
        assert!(cards.iter().filter(|card| card.installed).count() == 1);
    }

    #[test]
    fn detail_carries_persona_tools_and_skills() {
        let catalog = catalog();
        let template = catalog.find("a-share-researcher").expect("模板");
        let detail = catalog
            .detail("a-share-researcher", Vec::new())
            .expect("详情");
        assert_eq!(detail.persona, template.template.persona);
        assert_eq!(
            detail.tools,
            crate::bot_tool_names::map_catalog_tools(&template.template.tools_allow).tools,
            "详情展示的是映射后的工具面（不是 dsalpha 旧名）"
        );
        assert_eq!(detail.skills, template.template.skills);
        assert!(detail.installs.is_empty());
        assert!(catalog.detail("no-such-bot", Vec::new()).is_none());
    }

    #[test]
    fn categories_are_labelled_by_locale() {
        let catalog = catalog();
        let zh = catalog.categories("zh");
        let en = catalog.categories("en");
        assert_eq!(zh[0].id, "research");
        assert_eq!(zh[0].label, "研究");
        assert_eq!(en[0].label, "Research");
        assert_eq!(resolve_locale(Some("zh-CN,zh;q=0.9")), "zh");
        assert_eq!(resolve_locale(Some("en-US")), "en");
        assert_eq!(resolve_locale(None), "en");
    }

    // ---------------------------------------------------------------- 安装

    #[tokio::test]
    async fn install_copies_the_template_and_writes_the_journal() {
        let state = state();
        let ws = workspace(&state, "user-a", "研究").await;
        let template = catalog().find("a-share-researcher").expect("模板").clone();

        let result = install(
            &state,
            "user-a",
            ws.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect("安装");

        let bot = state
            .stores
            .bots
            .get_bot(result.bot.bot_id)
            .await
            .expect("读 bot")
            .expect("bot 存在");
        assert_eq!(bot.name, "A股研究员");
        assert_eq!(bot.role, "analyst");
        assert_eq!(bot.workspace_id, Some(ws.id.as_uuid()));
        assert_eq!(bot.persona, template.template.persona);
        assert_eq!(bot.skills, template.template.skills);
        let expected_tools =
            crate::bot_tool_names::map_catalog_tools(&template.template.tools_allow);
        assert_eq!(bot.tools_allow, expected_tools.tools);
        assert!(
            bot.tools_allow
                .iter()
                .all(|name| crate::bot_tool_names::KNOWN_TOOL_NAMES.contains(&name.as_str())),
            "安装后的白名单必须是 registry 的名字"
        );
        assert!(
            !bot.tools_allow.is_empty(),
            "a-share-researcher 映射后仍有可用工具"
        );
        assert_eq!(result.dropped_tools, expected_tools.dropped);
        assert_eq!(bot.tools_deny, template.template.tools_deny);
        assert_eq!(bot.approval.as_str(), template.template.approval);
        assert_eq!(bot.avatar["emoji"], template.icon);

        let journal = state
            .stores
            .bot_market
            .list("user-a")
            .await
            .expect("journal");
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].id, result.install_id);
        assert_eq!(journal[0].slug, "a-share-researcher");
        assert_eq!(journal[0].version, template.version);
        assert_eq!(journal[0].bot_id, result.bot.bot_id);
        assert_eq!(journal[0].workspace_id, ws.id.as_uuid());

        let installed = state
            .stores
            .bot_market
            .installed_slugs("user-a")
            .await
            .expect("installed_slugs");
        assert!(installed.contains("a-share-researcher"));
        let card = catalog()
            .card(
                "a-share-researcher",
                installed.contains("a-share-researcher"),
            )
            .expect("卡片");
        assert!(card.installed);
    }

    #[tokio::test]
    async fn install_suffixes_a_taken_name() {
        let state = state();
        let ws = workspace(&state, "user-a", "研究").await;
        seed_bot(&state, "user-a", ws.id.as_uuid(), "A股研究员").await;

        let result = install(
            &state,
            "user-a",
            ws.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect("安装");
        assert_eq!(result.bot.name, "A股研究员 2");

        // 显式名字也走同一套后缀逻辑。
        let result = install(
            &state,
            "user-a",
            ws.id.as_uuid(),
            "a-share-researcher",
            Some("我的研究员"),
        )
        .await
        .expect("安装");
        assert_eq!(result.bot.name, "我的研究员");
        let result = install(
            &state,
            "user-a",
            ws.id.as_uuid(),
            "a-share-researcher",
            Some("我的研究员"),
        )
        .await
        .expect("安装");
        assert_eq!(result.bot.name, "我的研究员 2");
    }

    #[tokio::test]
    async fn install_refuses_a_full_workspace() {
        let state = state();
        let ws = workspace(&state, "user-a", "研究").await;
        for index in 0..MAX_WORKSPACE_BOTS {
            seed_bot(&state, "user-a", ws.id.as_uuid(), &format!("bot-{index}")).await;
        }

        let err = install(
            &state,
            "user-a",
            ws.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect_err("工作区已满");
        assert_eq!(err.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(err.detail_json()["code"], "market_workspace_full");
        assert_eq!(err.detail_json()["limit"], 20);
    }

    #[tokio::test]
    async fn install_refuses_home() {
        let state = state();
        let home = workspace(&state, "user-a", "home").await;

        let err = install(
            &state,
            "user-a",
            home.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect_err("Home 不可装");
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "market_home_workspace");
    }

    #[tokio::test]
    async fn install_refuses_someone_elses_workspace() {
        let state = state();
        let other = workspace(&state, "user-b", "别人的").await;

        let err = install(
            &state,
            "user-a",
            other.id.as_uuid(),
            "a-share-researcher",
            None,
        )
        .await
        .expect_err("不是自己的工作区");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.detail_json()["code"], "workspace_not_found");
    }

    #[tokio::test]
    async fn install_refuses_an_unknown_slug() {
        let state = state();
        let ws = workspace(&state, "user-a", "研究").await;
        let err = install(&state, "user-a", ws.id.as_uuid(), "no-such-bot", None)
            .await
            .expect_err("未知模板");
        assert_eq!(err.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(err.detail_json()["code"], "market_bot_not_found");
    }
}

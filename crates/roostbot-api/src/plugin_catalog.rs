//! 迁移自 dsalpha 的 9 个插件包：`assets/plugins/<pack>/plugin.json` 是展示层事实。
//!
//! # 为什么 `include_str!` 而不是运行时读目录
//!
//! - 目录**编进二进制**：不依赖进程 cwd、也不要求部署时把 `assets/` 带在身边，
//!   与内置 Bot 市场（`assets/bot-market/catalog.json`）同一策略；
//! - 9 个包在编译期确定，漏接会让 `catalog_covers_every_directory` 红；
//! - 同一个 build 的所有部署拿到同一份目录，不会因为"某个机器少拷了一个目录"
//!   而让 `GET /api/v1/marketplace` 悄悄少几个包。
//!
//! # 边界
//!
//! 这里**只做展示**：不安装、不启动、不把 Python server 接进工具面。运行需要
//! 沙箱 sidecar（见 `assets/plugins/README.md` 与 `assets/mcp/servers/README.md`）。
//! MCP 预设的机器可读要求（`requires`）在 `assets/mcp/<pack>.json`，本模块只把
//! 它翻译成人话，不复制第二份。
//!
//! # 字段对应
//!
//! 前端类型是 `apps/web/src/pages/ChatAgent/utils/api/marketplace.ts` 的
//! `MarketplaceResponse` / `MarketplaceEntry`（本仓前端只认这个形状）。`plugin.json`
//! 没有分类、图标、安装状态，这些由 [`category_of`] / [`icon_url`] / 常量补上；
//! 详细对应见 `assets/plugins/README.md`。

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 包来源（`plugin.json` 的 `repository` 是它包装的上游项目，不是插件自己的出处）。
const SOURCE_BASE: &str = "https://github.com/roost-infra/dsalpha/tree/main/plugins";

/// 一个包：目录名（= 资产路径）与编译进来的 `plugin.json`。
///
/// 新增包 = 拷贝目录 + 在这里加一行；测试会把这张表和磁盘目录逐项对齐。
macro_rules! manifest {
    ($pack:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/plugins/",
            $pack,
            "/plugin.json"
        ))
    };
}

/// 9 个迁移包，按 dsalpha 的目录名排序。
pub const PACK_SOURCES: &[(&str, &str)] = &[
    ("a-share", manifest!("a-share")),
    ("alternative_data", manifest!("alternative_data")),
    (
        "langalpha_deliverables",
        manifest!("langalpha_deliverables"),
    ),
    ("langalpha_market_data", manifest!("langalpha_market_data")),
    ("langalpha_research", manifest!("langalpha_research")),
    ("langalpha_service", manifest!("langalpha_service")),
    ("sec-filings", manifest!("sec-filings")),
    ("trading-desk", manifest!("trading-desk")),
    ("yfinance", manifest!("yfinance")),
];

/// 前端 Discover 的分类 chip；`None` = 前端归到 `other`。
///
/// `plugin.json` 没有分类字段，这是展示层映射（不是第二份目录元数据）：
/// 数据连接器进 `data`，研究报告进 `research`，交付物进 `reporting`，
/// 交易技能进 `trading`；`langalpha_service` 是平台/自动化，没有对应 chip。
#[must_use]
pub fn category_of(pack: &str) -> Option<&'static str> {
    match pack {
        "a-share" | "alternative_data" | "langalpha_market_data" | "sec-filings" | "yfinance" => {
            Some("data")
        }
        "langalpha_research" => Some("research"),
        "langalpha_deliverables" => Some("reporting"),
        "trading-desk" => Some("trading"),
        _ => None,
    }
}

/// 图标恒 `None`：`plugin.json` 里的 `icon` 是厂商域名/外站 URL，而前端
/// `bundleArt()` 只接受本站路径；给一个外站地址只会渲染成坏图，交给前端画
/// fallback mark 更诚实。
const ICON_URL: Option<&str> = None;

// ------------------------------------------------------------------ 输出类型

/// 前端 `MarketplaceEntry` 的一个条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketplaceEntry {
    pub name: String,
    pub description: String,
    pub category: Option<&'static str>,
    pub license: Option<String>,
    pub publisher: Option<Publisher>,
    pub homepage: Option<String>,
    pub icon_url: Option<String>,
    pub keywords: Vec<String>,
    pub auth: Option<&'static str>,
    pub requires: Option<String>,
    pub coverage: Option<Value>,
    pub contents: Option<Contents>,
    pub source_url: String,
    pub installed: bool,
    pub plugin: Option<String>,
    pub update_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Publisher {
    pub name: String,
    pub url: Option<String>,
    /// 目录由本产品发布，不是"上游 server 厂商自营"的标记。
    pub official: bool,
}

/// 前端 `MarketplaceContents`：安装会加什么、要哪几把钥匙。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Contents {
    pub connectors: Vec<String>,
    /// 技能资产在另一条迁移线；这里**不猜**数量，没有文件就是空。
    pub skills: Vec<String>,
    pub keys: Vec<KeyAsk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyAsk {
    pub name: String,
    pub label: String,
}

// ------------------------------------------------------------------ plugin.json

/// `plugin.json` 的严格形状：未知字段 = 上游改了契约，测试会红。
// 字段是 plugin.json 契约的一部分（`deny_unknown_fields` 要求声明），
// 展示层不消费；保留解析是为了上游改契约时测试能报出来。
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginManifest {
    #[serde(rename = "$schema", default)]
    schema: Option<String>,
    name: String,
    #[serde(default)]
    version: Option<String>,
    description: String,
    #[serde(default)]
    author: Option<Author>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    extensions: Option<Extensions>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Author {
    name: String,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Extensions {
    #[serde(rename = "ai.langalpha", default)]
    ai_langalpha: Option<AiLangAlpha>,
}

// 字段是 plugin.json 契约的一部分（`deny_unknown_fields` 要求声明），
// 展示层不消费；保留解析是为了上游改契约时测试能报出来。
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AiLangAlpha {
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    servers: BTreeMap<String, ServerMeta>,
}

// 字段是 plugin.json 契约的一部分（`deny_unknown_fields` 要求声明），
// 展示层不消费；保留解析是为了上游改契约时测试能报出来。
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerMeta {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    instruction: Option<String>,
    #[serde(default)]
    tool_exposure_mode: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    vault_blueprints: Vec<VaultBlueprint>,
}

// 字段是 plugin.json 契约的一部分（`deny_unknown_fields` 要求声明），
// 展示层不消费；保留解析是为了上游改契约时测试能报出来。
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultBlueprint {
    name: String,
    label: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    docs_url: Option<String>,
    #[serde(default)]
    regex: Option<String>,
}

impl PluginManifest {
    fn connector_names(&self) -> Vec<String> {
        self.extensions
            .as_ref()
            .and_then(|extensions| extensions.ai_langalpha.as_ref())
            .map(|extensions| extensions.servers.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn keys(&self) -> Vec<KeyAsk> {
        self.extensions
            .as_ref()
            .and_then(|extensions| extensions.ai_langalpha.as_ref())
            .map(|extensions| {
                extensions
                    .servers
                    .values()
                    .flat_map(|server| server.vault_blueprints.iter())
                    .map(|blueprint| KeyAsk {
                        name: blueprint.name.clone(),
                        label: blueprint.label.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------------ 目录

static CATALOG: OnceLock<Result<Vec<MarketplaceEntry>, String>> = OnceLock::new();

/// 解析后的 9 条目录。只解析一次；坏资产回错误（调用方翻成 500，不吞）。
///
/// # Errors
///
/// `assets/plugins/<pack>/plugin.json` 不是合法 JSON 或含未知字段。
pub fn entries() -> Result<&'static [MarketplaceEntry], String> {
    match CATALOG.get_or_init(|| {
        PACK_SOURCES
            .iter()
            .map(|(pack, raw)| entry(pack, raw))
            .collect()
    }) {
        Ok(entries) => Ok(entries.as_slice()),
        Err(err) => Err(err.clone()),
    }
}

fn entry(pack: &'static str, raw: &'static str) -> Result<MarketplaceEntry, String> {
    let manifest: PluginManifest = serde_json::from_str(raw)
        .map_err(|err| format!("assets/plugins/{pack}/plugin.json 不合法: {err}"))?;
    let connectors = manifest.connector_names();
    let keys = manifest.keys();
    let preset = crate::mcp_presets::bundled_pack(&manifest.name);
    // 需要 key 的两种来源：插件自己声明了 vault_blueprints，或者它的 MCP 预设
    // 要求里带了 KEY/TOKEN。其余有 server 的包按"无需认证"展示。
    let needs_key = !keys.is_empty()
        || preset.is_some_and(|preset| {
            preset
                .requires
                .iter()
                .any(|need| need.contains("KEY") || need.contains("TOKEN"))
        });
    let auth = if needs_key {
        Some("api-key")
    } else if connectors.is_empty() {
        None
    } else {
        Some("none")
    };
    let contents = if connectors.is_empty() && keys.is_empty() {
        // 纯技能包：没有 connectors/skills 资产可声明，交给前端按
        // `addsConnector()` 的兜底规则归到 Skills 区。
        None
    } else {
        Some(Contents {
            connectors,
            skills: Vec::new(),
            keys,
        })
    };
    let requires = preset.map_or_else(
        || "Nothing (skills only)".to_owned(),
        |preset| preset.requires.join(", "),
    );
    Ok(MarketplaceEntry {
        name: manifest.name,
        description: manifest.description,
        category: category_of(pack),
        license: manifest.license,
        publisher: manifest.author.map(|author| Publisher {
            name: author.name,
            url: author.url,
            official: true,
        }),
        homepage: manifest.homepage,
        icon_url: ICON_URL.map(str::to_owned),
        keywords: manifest.keywords,
        auth,
        requires: Some(requires),
        coverage: None,
        contents,
        source_url: format!("{SOURCE_BASE}/{pack}"),
        installed: false,
        plugin: None,
        update_available: false,
    })
}

/// `GET /api/v1/marketplace` 的完整响应（前端 `MarketplaceResponse` + `source`）。
///
/// `vocabulary` 是空表：9 个包没有声明资产类别 × 地区的覆盖矩阵，前端会给空
/// chip；`source: "bundled"` 标记"这些条目编进了二进制，不是运维放的
/// `marketplace.json`"。
///
/// # Errors
///
/// 同 [`entries`]。
pub fn response() -> Result<Value, String> {
    let entries = entries()?;
    Ok(json!({
        "configured": true,
        "name": "dsalpha plugin packs",
        "description": "The nine plugin packs migrated from dsalpha: market-data servers, research and deliverable skills.",
        "url": "https://github.com/roost-infra/dsalpha",
        "source": "bundled",
        "vocabulary": { "assets": [], "regions": [], "data": [] },
        "entries": entries,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use super::*;

    /// 1) 9 个包全部出现。
    #[test]
    fn catalog_has_nine_entries() {
        let entries = entries().expect("内置目录必须可解析");
        assert_eq!(entries.len(), 9);
        let names: HashSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names.len(), 9, "插件名必须唯一: {names:?}");
        assert!(names.contains("a-share"));
        assert!(names.contains("alternative-data"));
        assert!(names.contains("langalpha-market-data"));
        assert!(names.contains("langalpha-research"));
        assert!(names.contains("trading-desk"));
        assert!(names.contains("yfinance"));
    }

    /// 2) 嵌入的 9 个包与磁盘上的目录逐项一致：新增目录忘接线会红。
    #[test]
    fn catalog_covers_every_directory() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/plugins");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("读 assets/plugins")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        on_disk.sort();
        let mut wired: Vec<String> = PACK_SOURCES
            .iter()
            .map(|(pack, _)| (*pack).to_owned())
            .collect();
        wired.sort();
        assert_eq!(on_disk, wired, "assets/plugins 目录与 PACK_SOURCES 不一致");
    }

    /// 3) 前端 `MarketplaceEntry` 的必填字段都有值（`contents` 除外，见类型注释）。
    #[test]
    fn entry_fields_are_complete() {
        for entry in entries().expect("内置目录必须可解析") {
            assert!(!entry.name.is_empty(), "{entry:?}");
            assert!(!entry.description.is_empty(), "{entry:?}");
            assert!(entry.publisher.is_some(), "缺少 publisher: {entry:?}");
            assert!(
                entry.publisher.as_ref().is_some_and(|p| !p.name.is_empty()),
                "{entry:?}"
            );
            assert!(entry.license.is_some(), "缺少 license: {entry:?}");
            assert!(!entry.keywords.is_empty(), "缺少 keywords: {entry:?}");
            assert!(
                entry.source_url.starts_with(SOURCE_BASE),
                "source_url 必须指向目录出处: {entry:?}"
            );
            assert!(!entry.installed && entry.plugin.is_none() && !entry.update_available);
            // 纯技能包没有 contents；有 connector 的包必须列出它们。
            if entry.contents.is_some() {
                assert!(
                    !entry.contents.as_ref().expect("Some").connectors.is_empty()
                        || !entry.contents.as_ref().expect("Some").keys.is_empty(),
                    "{entry:?}"
                );
            }
        }
    }

    /// 4) 分类/认证/内容按包落位：数据包进 Connectors，纯技能包进 Skills。
    #[test]
    fn categories_and_contents_land_where_the_frontend_expects() {
        let entries = entries().expect("内置目录必须可解析");
        let find = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("缺 {name}"))
        };

        let a_share = find("a-share");
        assert_eq!(a_share.category, Some("data"));
        assert_eq!(a_share.auth, Some("none"));
        assert_eq!(
            a_share.contents.as_ref().expect("有 connector").connectors,
            vec!["aktools".to_owned()]
        );

        let alternative = find("alternative-data");
        assert_eq!(alternative.auth, Some("api-key"), "x_api 要 bearer token");
        assert_eq!(
            alternative
                .contents
                .as_ref()
                .expect("有 keys")
                .keys
                .iter()
                .map(|key| key.name.as_str())
                .collect::<Vec<_>>(),
            vec!["X_BEARER_TOKEN"]
        );

        let market_data = find("langalpha-market-data");
        assert_eq!(market_data.auth, Some("api-key"), "FMP/GINLIX 要 key");
        assert_eq!(market_data.category, Some("data"));

        let research = find("langalpha-research");
        assert_eq!(research.category, Some("research"));
        assert_eq!(research.auth, None);
        assert!(research.contents.is_none(), "技能资产不在这条迁移线");

        let service = find("langalpha-service");
        assert_eq!(service.category, None, "没有对应 chip");
        assert_eq!(service.requires.as_deref(), Some("Nothing (skills only)"));
    }

    /// 5) 响应幂等：同一份资产解析两次得到同一个 JSON。
    #[test]
    fn response_is_idempotent() {
        assert_eq!(response().expect("响应"), response().expect("响应"));
    }

    /// 6) 响应形状对齐前端 `MarketplaceResponse`：`entries` 不是 `plugins`。
    #[test]
    fn response_uses_the_frontend_shape() {
        let response = response().expect("响应");
        assert_eq!(response["configured"], true);
        assert_eq!(
            response["source"], "bundled",
            "source 从 static 改为 bundled"
        );
        assert_eq!(response["entries"].as_array().map(Vec::len), Some(9));
        assert!(
            response.get("plugins").is_none(),
            "前端读 entries；旧 plugins 键已废弃"
        );
        assert!(response["vocabulary"].is_object());
        assert_eq!(response["vocabulary"]["assets"], json!([]));
        let first = &response["entries"][0];
        assert!(first["name"].is_string());
        assert!(first["source_url"].is_string());
        assert_eq!(first["installed"], false);
        assert_eq!(first["update_available"], false);
    }

    /// 7) 每个人话 `requires` 都来自对应 MCP 预设的机器可读 `requires`。
    #[test]
    fn requires_matches_the_pack_preset() {
        for entry in entries().expect("内置目录必须可解析") {
            let Some(preset) = crate::mcp_presets::bundled_pack(&entry.name) else {
                continue;
            };
            let rendered = preset.requires.join(", ");
            assert_eq!(
                entry.requires.as_deref(),
                Some(rendered.as_str()),
                "{} 的 requires 必须与 assets/mcp 预设一致",
                entry.name
            );
        }
    }

    /// 8) "工具/技能计数"：有 `mcp.json` 的包，目录里的 connectors 必须与
    ///    `assets/mcp/<pack>.json` 的 server 清单逐项一致（少一个 server 或
    ///    多一个 connector 都会红）。技能资产不在这条迁移线，`skills` 恒空。
    #[test]
    fn connectors_match_the_pack_preset() {
        let mut preset_packs = 0;
        for entry in entries().expect("内置目录必须可解析") {
            let Some(preset) = crate::mcp_presets::bundled_pack(&entry.name) else {
                assert!(
                    entry.contents.is_none(),
                    "{} 没有 MCP 预设，不该声明 connectors",
                    entry.name
                );
                continue;
            };
            preset_packs += 1;
            let contents = entry
                .contents
                .as_ref()
                .unwrap_or_else(|| panic!("{} 有 MCP 预设但没有 contents", entry.name));
            let mut expected: Vec<&str> = preset.servers.keys().map(String::as_str).collect();
            expected.sort_unstable();
            let connectors: Vec<&str> = contents.connectors.iter().map(String::as_str).collect();
            assert_eq!(
                connectors, expected,
                "{} 的 connectors 必须与 assets/mcp/<pack>.json 的 server 一致",
                entry.name
            );
            assert!(
                contents.skills.is_empty(),
                "{}: 技能资产在另一条迁移线，这里不猜",
                entry.name
            );
        }
        assert_eq!(preset_packs, 5, "带 mcp.json 的包应有 5 个");
    }
}

//! 迁移自 dsalpha 的 10 个插件包：`assets/plugins/<pack>/plugin.json` 是展示层事实。
//!
//! # 为什么 `include_str!` 而不是运行时读目录
//!
//! - 目录**编进二进制**：不依赖进程 cwd、也不要求部署时把 `assets/` 带在身边，
//!   与内置 Bot 市场（`assets/bot-market/catalog.json`）同一策略；
//! - 10 个包在编译期确定，漏接会让 `catalog_covers_every_directory` 红；
//! - 同一个 build 的所有部署拿到同一份目录，不会因为"某个机器少拷了一个目录"
//!   而让 `GET /api/v1/marketplace` 悄悄少几个包。
//!
//! # 边界
//!
//! 本模块**只做展示**：读 `plugin.json` 拼目录项，不安装、不启动、不碰沙箱。
//! 真正的落地在别处——安装与 fan-out 在 `plugin_fanout`，装完之后"把 MCP 装进
//! 用户沙箱"在 `plugin_sandbox`（ADR 0054）。包清单里的 `mcp.json` 由
//! [`mcp_document`] 拼出来，只做字段搬运，不解释 `sandbox` 块。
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

/// 10 个迁移包，按 dsalpha 的目录名排序（`quant-mcp` 是最后一个）。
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
    ("quant-mcp", manifest!("quant-mcp")),
];

/// `assets/plugins/<pack>/README.md`（10 个包都有）。
macro_rules! readme {
    ($pack:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/plugins/",
            $pack,
            "/README.md"
        ))
    };
}

/// `assets/mcp/<pack>.json`（只有 6 个包有 MCP server）。
macro_rules! mcp_manifest {
    ($pack:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/mcp/",
            $pack,
            ".json"
        ))
    };
}

/// 一个内置包：安装时从这些编译进来的资产组装成包，不经过 GitHub / 网络。
///
/// `dir` 是资产目录，`name` 是 `plugin.json.name`（也是 marketplace 条目名与
/// `{pack}` 路径参数的规范拼写；目录名与规范名不同时两者都接受）。
pub struct BundledPlugin {
    pub dir: &'static str,
    pub name: &'static str,
    pub manifest: &'static str,
    pub readme: &'static str,
    /// `Some` = 有 `assets/mcp/<dir>.json`，安装时生成 `mcp.json`。
    pub mcp: Option<&'static str>,
}

/// 10 个内置包。加包 = 拷贝资产 + 在这里加一行；单元测试会逐项对齐
/// `PACK_SOURCES` 与磁盘目录。
pub const BUNDLED_PLUGINS: &[BundledPlugin] = &[
    BundledPlugin {
        dir: "a-share",
        name: "a-share",
        manifest: manifest!("a-share"),
        readme: readme!("a-share"),
        mcp: Some(mcp_manifest!("a-share")),
    },
    BundledPlugin {
        dir: "alternative_data",
        name: "alternative-data",
        manifest: manifest!("alternative_data"),
        readme: readme!("alternative_data"),
        mcp: Some(mcp_manifest!("alternative_data")),
    },
    BundledPlugin {
        dir: "langalpha_deliverables",
        name: "langalpha-deliverables",
        manifest: manifest!("langalpha_deliverables"),
        readme: readme!("langalpha_deliverables"),
        mcp: None,
    },
    BundledPlugin {
        dir: "langalpha_market_data",
        name: "langalpha-market-data",
        manifest: manifest!("langalpha_market_data"),
        readme: readme!("langalpha_market_data"),
        mcp: Some(mcp_manifest!("langalpha_market_data")),
    },
    BundledPlugin {
        dir: "langalpha_research",
        name: "langalpha-research",
        manifest: manifest!("langalpha_research"),
        readme: readme!("langalpha_research"),
        mcp: None,
    },
    BundledPlugin {
        dir: "langalpha_service",
        name: "langalpha-service",
        manifest: manifest!("langalpha_service"),
        readme: readme!("langalpha_service"),
        mcp: None,
    },
    BundledPlugin {
        dir: "sec-filings",
        name: "sec-filings",
        manifest: manifest!("sec-filings"),
        readme: readme!("sec-filings"),
        mcp: Some(mcp_manifest!("sec-filings")),
    },
    BundledPlugin {
        dir: "trading-desk",
        name: "trading-desk",
        manifest: manifest!("trading-desk"),
        readme: readme!("trading-desk"),
        mcp: None,
    },
    BundledPlugin {
        dir: "yfinance",
        name: "yfinance",
        manifest: manifest!("yfinance"),
        readme: readme!("yfinance"),
        mcp: Some(mcp_manifest!("yfinance")),
    },
    BundledPlugin {
        dir: "quant-mcp",
        name: "quant-mcp",
        manifest: manifest!("quant-mcp"),
        readme: readme!("quant-mcp"),
        mcp: Some(mcp_manifest!("quant-mcp")),
    },
];

/// 按 `{pack}` 找内置包：接受规范名（`langalpha-market-data`）或资产目录名
/// （`langalpha_market_data`），与安装入口的路径参数一致。
#[must_use]
pub fn bundled_plugin(pack: &str) -> Option<&'static BundledPlugin> {
    BUNDLED_PLUGINS
        .iter()
        .find(|plugin| plugin.name == pack || plugin.dir == pack)
}

impl BundledPlugin {
    /// 组装安装管线认的包：`plugin.json` + README +（有 MCP 时）由
    /// `assets/mcp/<dir>.json` 生成的 `mcp.json`。
    ///
    /// 生成 `mcp.json` 而不是直接吃预设文件：安装器只认
    /// `{"mcpServers": {…}}` 的 closed schema，预设里的 `requires` / `enabled`
    /// 是目录展示字段。server 的 `transport` 保留为 `type`，`env` 只保留键名
    /// 语义（值仍以原样写进包；fan-out 只落键名，值不落库）。
    ///
    /// # Errors
    ///
    /// `assets/mcp/<dir>.json` 不是合法 JSON / 含未知字段；生成后的文档无法
    /// 序列化（实际不会发生）。
    pub fn package_files(&self) -> Result<crate::plugins_package::PackageFiles, String> {
        let mut files = crate::plugins_package::PackageFiles::new();
        files.insert(
            "plugin.json".to_owned(),
            install_manifest(self.manifest, self.dir)?,
        );
        files.insert("README.md".to_owned(), self.readme.as_bytes().to_vec());
        if let Some(raw) = self.mcp {
            let preset: crate::mcp_presets::McpPackPreset = serde_json::from_str(raw)
                .map_err(|err| format!("assets/mcp/{}.json 不合法: {err}", self.dir))?;
            // 再解析一次 `plugin.json`：`BundledPlugin` 只留原文（`&'static str`），
            // 而 server 的 description / instruction 就写在那份原文里。解析只发生在
            // 真去组装包的时候，不在目录查询路径上。
            let manifest: PluginManifest = serde_json::from_str(self.manifest)
                .map_err(|err| format!("assets/plugins/{}/plugin.json 不合法: {err}", self.dir))?;
            let document = mcp_document(&preset, &manifest);
            let bytes = serde_json::to_vec_pretty(&document)
                .map_err(|err| format!("assets/mcp/{}.json 序列化失败: {err}", self.dir))?;
            files.insert("mcp.json".to_owned(), bytes);
        }
        Ok(files)
    }
}

/// 展示用的 `plugin.json`（Agent Plugins 规范，`author` 是对象）→ 安装器
/// 认的清单（`author` 是字符串）。目录展示继续读原文，安装包只做这一处归一化。
fn install_manifest(raw: &str, dir: &str) -> Result<Vec<u8>, String> {
    let mut manifest: Value = serde_json::from_str(raw)
        .map_err(|err| format!("assets/plugins/{dir}/plugin.json 不合法: {err}"))?;
    if let Some(object) = manifest.as_object_mut()
        && let Some(author) = object.get_mut("author")
        && let Some(name) = author
            .as_object()
            .and_then(|author| author.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    {
        *author = Value::String(name);
    }
    serde_json::to_vec_pretty(&manifest)
        .map_err(|err| format!("assets/plugins/{dir}/plugin.json 序列化失败: {err}"))
}

/// 预设的 `servers` → 安装器的 `mcp.json`。
fn mcp_document(preset: &crate::mcp_presets::McpPackPreset, manifest: &PluginManifest) -> Value {
    let mut servers = serde_json::Map::new();
    for (key, server) in &preset.servers {
        let mut entry = serde_json::Map::new();
        entry.insert("type".to_owned(), Value::String(server.transport.clone()));
        if let Some(command) = &server.command {
            entry.insert("command".to_owned(), Value::String(command.clone()));
        }
        if !server.args.is_empty() {
            entry.insert("args".to_owned(), json!(server.args));
        }
        if !server.env.is_empty() {
            entry.insert("env".to_owned(), json!(server.env));
        }
        if let Some(url) = server.url.as_ref().or(server.default_url.as_ref()) {
            entry.insert("url".to_owned(), Value::String(url.clone()));
        }
        // 放置与沙箱落地块原样透传：安装器（`plugin_fanout`）才是解释它们的地方，
        // 目录层不许在这里悄悄丢掉——丢掉的后果正是 ADR 0054 背景里那条
        // "内置包的 7 个 http 服务反而成了控制面 preset"。
        if let Some(placement) = &server.placement {
            entry.insert("placement".to_owned(), Value::String(placement.clone()));
        }
        if let Some(sandbox) = &server.sandbox {
            entry.insert("sandbox".to_owned(), sandbox.clone());
        }
        // 展示/路由元数据从 `plugin.json` 搬到 `mcp.json`：`mcp_document` 是
        // 安装器唯一读得到的清单，元数据不在这里出现就等于不存在（见 `ServerMeta`
        // 的注释）。空值不写，保持"没声明"与"声明为空"不混。
        if let Some(meta) = manifest.server_meta(key) {
            if let Some(description) = meta.description.as_deref()
                && !description.trim().is_empty()
            {
                entry.insert(
                    "description".to_owned(),
                    Value::String(description.trim().to_owned()),
                );
            }
            if let Some(instruction) = meta.instruction.as_deref()
                && !instruction.trim().is_empty()
            {
                entry.insert(
                    "instruction".to_owned(),
                    Value::String(instruction.trim().to_owned()),
                );
            }
            if let Some(mode) = meta.tool_exposure_mode.as_deref()
                && !mode.trim().is_empty()
            {
                entry.insert(
                    "tool_exposure_mode".to_owned(),
                    Value::String(mode.trim().to_owned()),
                );
            }
        }
        servers.insert(key.clone(), Value::Object(entry));
    }
    json!({ "mcpServers": Value::Object(servers) })
}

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
        "quant-mcp" => Some("research"),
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
    /// `bundled` = 编进二进制、安装走 `POST /plugins/bundled/{pack}/install`；
    /// 外部条目（未来的 marketplace.json）是 `external`，仍按 `source_url` 安装。
    pub source: &'static str,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AiLangAlpha {
    /// `plugin.json` 契约的一部分（`deny_unknown_fields` 要求声明）；展示层用
    /// 目录项的 `icon_url`，安装期不消费它。
    #[serde(default)]
    #[allow(dead_code)]
    icon: Option<String>,
    #[serde(default)]
    servers: BTreeMap<String, ServerMeta>,
}

/// `plugin.json.extensions["ai.langalpha"].servers.<key>`。
///
/// ADR 0054 起这三条不再只是"展示层元数据"：`mcp_document` 把它们写进
/// `mcp.json` 的对应条目，于是安装完它们会落在 `mcp_servers` 行上，再通过
/// `mcp_surface::workspace_capability_section` 进 system prompt——**这才是
/// agent 知道自己有这套工具、以及该在什么时候用它的那条路**。丢掉它们，
/// 模型只会看到一个光秃秃的 server 名和工具数量。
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

    /// `extensions["ai.langalpha"].servers.<key>`；没有就 `None`。
    fn server_meta(&self, name: &str) -> Option<&ServerMeta> {
        self.extensions
            .as_ref()
            .and_then(|extensions| extensions.ai_langalpha.as_ref())
            .and_then(|extensions| extensions.servers.get(name))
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
        source: "bundled",
        source_url: format!("{SOURCE_BASE}/{pack}"),
        installed: false,
        plugin: None,
        update_available: false,
    })
}

/// `GET /api/v1/marketplace` 的完整响应（前端 `MarketplaceResponse` + `source`）。
///
/// `vocabulary` 是空表：这些包没有声明资产类别 × 地区的覆盖矩阵，前端会给空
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

    /// 1) 10 个包全部出现。
    #[test]
    fn catalog_has_ten_entries() {
        let entries = entries().expect("内置目录必须可解析");
        assert_eq!(entries.len(), 10);
        let names: HashSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names.len(), 10, "插件名必须唯一: {names:?}");
        assert!(names.contains("a-share"));
        assert!(names.contains("alternative-data"));
        assert!(names.contains("langalpha-market-data"));
        assert!(names.contains("langalpha-research"));
        assert!(names.contains("trading-desk"));
        assert!(names.contains("yfinance"));
    }

    /// 2) 嵌入的 10 个包与磁盘上的目录逐项一致：新增目录忘接线会红。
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
            assert_eq!(entry.source, "bundled", "内置条目必须标记安装来源");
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

    /// 3b) 每个内置条目都能离线组装并通过安装管线校验：
    ///     manifest 名字与目录表一致，MCP server 数与预设逐项一致。
    #[test]
    fn bundled_packages_assemble_and_validate() {
        assert_eq!(BUNDLED_PLUGINS.len(), 10);
        let mut mcp_packs = 0;
        for entry in entries().expect("内置目录必须可解析") {
            if entry.source != "bundled" {
                continue;
            }
            let bundled = bundled_plugin(&entry.name)
                .unwrap_or_else(|| panic!("{} 没有内置安装定义", entry.name));
            assert_eq!(bundled.name, entry.name, "目录表与 plugin.json 名字不一致");
            let files = bundled.package_files().expect("内置包必须能组装");
            assert!(files.contains_key("plugin.json"));
            assert!(files.contains_key("README.md"));

            let package = crate::plugins_package::validate_files(files, None, None)
                .unwrap_or_else(|err| panic!("{} 安装校验失败: {err:?}", entry.name));
            assert_eq!(package.name(), entry.name);
            let expected = crate::mcp_presets::bundled_pack(&entry.name)
                .map_or(0, |preset| preset.servers.len());
            assert_eq!(
                package.mcp.len(),
                expected,
                "{} 生成的 mcp.json server 数应与 assets/mcp 预设一致",
                entry.name
            );
            if bundled.mcp.is_some() {
                mcp_packs += 1;
                assert!(package.mcp_document.is_some());
            } else {
                assert!(package.mcp_document.is_none());
            }
        }
        assert_eq!(mcp_packs, 6, "带 MCP 预设的包应有 6 个");
    }

    /// 3c) `{pack}` 同时接受规范名与资产目录名。
    #[test]
    fn bundled_lookup_accepts_name_and_directory() {
        assert_eq!(
            bundled_plugin("langalpha-market-data").map(|pack| pack.dir),
            Some("langalpha_market_data")
        );
        assert_eq!(
            bundled_plugin("langalpha_market_data").map(|pack| pack.name),
            Some("langalpha-market-data")
        );
        assert!(bundled_plugin("not-a-pack").is_none());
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
        assert_eq!(response["entries"].as_array().map(Vec::len), Some(10));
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
        assert_eq!(preset_packs, 6, "带 mcp.json 的包应有 6 个");
    }
}

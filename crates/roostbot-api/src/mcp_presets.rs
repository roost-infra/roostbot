//! 预设 MCP 服务：`assets/mcp/*.json` 的解析、门禁与工具白名单。
//!
//! 与 [`crate::mcp_surface::BuiltinMcpCatalog`] 的分工：
//!
//! - 内置清单（`builtin_mcp.json`）回答"这个部署有哪些 MCP 服务"，是**前端列表**
//!   与每用户开关的数据源；
//! - 预设（本模块）回答"某个具体集成怎么接"：传输、地址从哪个环境变量来、
//!   **只暴露哪些工具**、工具描述要不要压缩。它是随仓库走的资产，不落库、不随
//!   用户/工作区变化。
//!
//! # 地址来源（为什么是 `url_env` + `default_url` 两个字段）
//!
//! - 声明了 `url_env` = **部署级开关**：环境变量没配 → `url: None`，能力关闭，
//!   **不注册**（诚实：不猜一个端口，也不留下"连不上但看起来已配置"的工具面）。
//! - 没声明 `url_env` 但有 `default_url` = 默认连本机固定地址。
//! - 两者都没有 → 同样是 `url: None`。
//!
//! # 门禁
//!
//! 解析失败 / 未知 `transport` / 未知 `tool_exposure_mode` / 空 `expose` /
//! 非法地址一律 `Err`（[`PresetError`]）：坏预设不该被"尽力而为"地猜成某个
//! 默认值——那会让"配置写错了"表现成"工具面里少了几个工具"，而没人知道为什么。
//!
//! # `enabled` / `requires` / `reason`（issue #34）
//!
//! - `enabled`（默认 `true`）：`false` 的预设**不注册**，只在
//!   `GET /api/v1/mcp/presets` 里列出来；
//! - `requires`：跑起来缺什么（`uv`、Python 包、env key、`npx`…），声明性，
//!   不做自动求值；
//! - `reason`：为什么禁用（`enabled: false` 时必填，不允许静默禁用）。
//!
//! 迁移自 dsalpha 的包用 `assets/mcp/<pack>.json`（一个文件挂多个 stdio server，
//! 见 [`McpPackPreset`]）：默认 `enabled: false`，列在同一个
//! `GET /api/v1/mcp/presets` 里，但永远不会被控制面注册——stdio 要 sidecar。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_store::{McpTransport, SnapshotToolDraft};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp_direct::{RESULT_MAX_BYTES, direct_tool_name, parameters_of, remote_tool_call};
use crate::mcp_oauth::{HttpMcpDiscovery, McpToolDiscovery};
use crate::mcp_stdio_bridge::{
    SandboxMcpTool, SandboxStdioBridge, SidecarSandbox, StdioBridgeManager, global_bridge_manager,
};
use crate::mcp_surface::valid_server_name;

/// 预设目录的环境变量。
pub const PRESETS_DIR_ENV: &str = "ROOSTBOT_MCP_PRESETS_DIR";
/// 仓库里带着的预设目录（相对当前工作目录）。
pub const DEFAULT_PRESETS_DIR: &str = "assets/mcp";

/// 预设目录：`ROOSTBOT_MCP_PRESETS_DIR` 优先，否则 `<cwd>/assets/mcp`。
#[must_use]
pub fn presets_dir() -> PathBuf {
    if let Ok(raw) = std::env::var(PRESETS_DIR_ENV) {
        let raw = raw.trim();
        if !raw.is_empty() {
            return PathBuf::from(raw);
        }
    }
    PathBuf::from(DEFAULT_PRESETS_DIR)
}

// ------------------------------------------------------------------ 暴露策略

/// 工具描述怎么进工具面（决定每个工具占多少上下文）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposureMode {
    /// 描述压到首句、≤ [`SUMMARY_DESCRIPTION_CHARS`] 字符；**参数 schema 原样保留**
    /// （模型要靠它传参，压缩 schema 等于让调用失败）。
    #[default]
    Summary,
    /// 服务端描述与 schema 原样透传。
    Full,
}

/// `summary` 模式下工具描述的长度上限（字符，不是字节）。
///
/// 与 [`crate::mcp_surface::SUMMARY_DESCRIPTION_CHARS`] 同值：两套词表（预设清单
/// 与 server 行）共用同一个压缩实现，避免同一份描述在两个层面算出不同字节。
pub const SUMMARY_DESCRIPTION_CHARS: usize = crate::mcp_surface::SUMMARY_DESCRIPTION_CHARS;

impl ToolExposureMode {
    /// 两个层面共用一套词表（ADR 0032 §2.5）：
    ///
    /// | 拼写 | 语义 |
    /// |---|---|
    /// | `summary` / `compact` | 压成摘要 |
    /// | `full` / `detailed` | 原样 |
    ///
    /// `detailed` 是**插件清单与前端表单里的拼写**（`assets/plugins/*/plugin.json`
    /// 一直在写它），接受它是为了不让同一份配置在两个层面得到相反的结果。
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "summary" | "compact" => Some(Self::Summary),
            "full" | "detailed" => Some(Self::Full),
            _ => None,
        }
    }

    /// 这个模式下这条描述该长什么样。
    ///
    /// 委托 [`crate::mcp_surface::exposure_description`]（唯一实现）：预设清单的
    /// `summary/full` 与 server 行的 `summary/detailed` 是同一套语义。
    #[must_use]
    pub fn describe(self, description: &str) -> String {
        let mode = match self {
            Self::Summary => roostbot_store::McpToolExposureMode::Summary,
            Self::Full => roostbot_store::McpToolExposureMode::Detailed,
        };
        crate::mcp_surface::exposure_description(mode, description)
    }
}

// ------------------------------------------------------------------ 错误

/// 预设加载/校验失败。[`Self::Read`] 之外都是**配置错**，不是运行时故障。
#[derive(Debug, thiserror::Error)]
pub enum PresetError {
    /// 读不到文件（配置指向了一个不存在的路径）。
    #[error("读取 preset {path} 失败: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    /// 文件不是合法 JSON（或含未知字段——拼错的字段名就是配置错）。
    #[error("preset {path} 不是合法 JSON: {message}")]
    Json { path: PathBuf, message: String },
    /// 缺必填字段。
    #[error("preset 缺必填字段: {field}")]
    MissingField { field: &'static str },
    /// `name` 不符合 server 名规则（`[a-z0-9_-]`，≤64）。
    #[error("preset 名字非法: {name}（小写字母/数字开头，只含 a-z0-9_-，≤64）")]
    InvalidName { name: String },
    /// 预设只接受 remote 传输：控制面自己拨得到地址，stdio 才有 wrapper 那条路。
    #[error("preset {name} 的 transport 不支持: {transport}（预设只接受 http / sse）")]
    UnknownTransport { name: String, transport: String },
    /// 未知的暴露策略。
    #[error(
        "preset {name} 的 tool_exposure_mode 未知: {mode}（只支持 summary / compact / full / detailed）"
    )]
    UnknownExposureMode { name: String, mode: String },
    /// `expose` 没列任何工具 = 这个预设接进来也等于没接。
    #[error("preset {name} 的 expose 为空（至少列一个工具）")]
    EmptyExpose { name: String },
    /// 域名为空。
    #[error("preset {name} 的 expose 里有空域名")]
    EmptyDomain { name: String },
    /// 工具名为空。
    #[error("preset {name} 的 expose.{domain} 里有空工具名")]
    EmptyToolName { name: String, domain: String },
    /// 地址不是 http(s) 绝对地址。
    #[error("preset 地址不是 http(s) 绝对地址: {url}")]
    InvalidUrl { url: String },
    /// 地址未配置（调用方应当跳过，而不是硬连 `default_url`）。
    #[error("preset {name} 没有配置地址（能力关闭）")]
    Unconfigured { name: String },
    /// `enabled: false` 却没写 `reason`：禁用了却不解释，等于让工具面静默少东西。
    #[error("preset {name} 是 disabled，但没有写 reason（禁用必须说明缺什么）")]
    DisabledWithoutReason { name: String },
    /// 包清单（`assets/mcp/<pack>.json`）里的 server 形状不对。
    #[error("pack {pack} 的 server {server} 不合法: {message}")]
    InvalidPackServer {
        pack: String,
        server: String,
        message: String,
    },
    /// 拉 `tools/list` 失败（连不上 / 协议不符 / 上游 5xx）。
    #[error("发现 {name} 的工具失败: {message}")]
    Discovery { name: String, message: String },
}

// ------------------------------------------------------------------ 预设

/// 一个解析并校验过的预设。
///
/// `url` 是**这次加载时**解析出的地址（见模块文档的地址来源）；`None` = 未配置，
/// 调用方应当**不注册**这个预设，而不是拿 `default_url` 硬连。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPreset {
    /// server 名（`<name>__<tool>` 的前缀）。
    pub name: String,
    /// 人话描述（列表页/诊断用）。
    pub description: Option<String>,
    /// 运维开关；`false` = 不注册，只在 `GET /api/v1/mcp/presets` 里展示。
    pub enabled: bool,
    /// 跑起来缺什么（uv / Python 包 / env key / npx …）。声明性，不自动求值。
    pub requires: Vec<String>,
    /// 为什么默认关闭（`enabled: false` 时必填；也是列表里的 `disabled_reason`）。
    pub reason: Option<String>,
    /// 传输方式（只会是 `http` / `sse`）。
    pub transport: McpTransport,
    /// 生效地址；`None` = 未配置（能力关闭）。
    pub url: Option<String>,
    /// 地址来源的环境变量名（声明了就是"部署开关"语义）。
    pub url_env: Option<String>,
    /// 备用地址（环境变量未声明时用它）。
    pub default_url: Option<String>,
    /// 域名 → 只暴露的工具名。**不在这个表里的工具一律不进工具面。**
    pub expose: BTreeMap<String, Vec<String>>,
    /// 描述压缩策略。
    pub tool_exposure_mode: ToolExposureMode,
}

impl McpPreset {
    /// URL 配了才算"能力可用"。
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.url.is_some()
    }

    /// 为什么这个预设当前不进工具面；`None` = 它会注册。
    ///
    /// 两种关闭：运维显式 `enabled: false`（带 `reason`），或地址没配
    /// （`url_env` 未设置）。列表接口把答案放进 `disabled_reason`，
    /// [`register_preset`] 据此**不注册**。
    #[must_use]
    pub fn disabled_reason(&self) -> Option<String> {
        if !self.enabled {
            return Some(
                self.reason
                    .clone()
                    .unwrap_or_else(|| "disabled by preset".to_owned()),
            );
        }
        self.url.is_none().then(|| match &self.url_env {
            Some(env) => format!("address not configured ({env} is unset)"),
            None => "address not configured".to_owned(),
        })
    }

    /// 某工具是否在 `expose` 里（跨域查）。
    #[must_use]
    pub fn is_exposed(&self, tool: &str) -> bool {
        self.expose
            .values()
            .any(|tools| tools.iter().any(|name| name == tool || name == "*"))
    }

    /// 这个工具属于哪个域（`expose` 表的逆查；只用于诊断与文档）。
    #[must_use]
    pub fn domain_of(&self, tool: &str) -> Option<&str> {
        self.expose
            .iter()
            .find(|(_, tools)| tools.iter().any(|name| name == tool))
            .map(|(domain, _)| domain.as_str())
    }

    /// `expose` 里所有工具（按域名字典序，去重）。
    #[must_use]
    pub fn exposed_tools(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for tools in self.expose.values() {
            for tool in tools {
                if !out.contains(&tool.as_str()) {
                    out.push(tool);
                }
            }
        }
        out
    }

    /// 暴露的工具总数（上下文成本估算里乘的那一项）。
    #[must_use]
    pub fn exposed_count(&self) -> usize {
        self.exposed_tools().len()
    }
}

/// 原始 JSON 形状（严格：未知字段即配置错）。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreset {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
    transport: String,
    #[serde(default)]
    url_env: Option<String>,
    #[serde(default)]
    default_url: Option<String>,
    #[serde(default)]
    expose: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    tool_exposure_mode: Option<String>,
}

/// 预设在没写 `enabled` 时是启用的（向后兼容既有的 `astock-data.json`）。
const fn default_enabled() -> bool {
    true
}

/// 读文件并校验（地址用真实环境变量解析）。
///
/// 这是生产入口：`url_env` 声明的变量缺失时得到 `url: None`，**不是**错误。
pub fn load_preset(path: &Path) -> Result<McpPreset, PresetError> {
    load_preset_with(path, |name| std::env::var(name).ok())
}

/// 同 [`load_preset`]，但地址来源可注入（测试用；避免进程级环境变量的竞态）。
pub fn load_preset_with(
    path: &Path,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<McpPreset, PresetError> {
    let text = std::fs::read_to_string(path).map_err(|source| PresetError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let raw: RawPreset = serde_json::from_str(&text).map_err(|err| PresetError::Json {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    validate(raw, lookup)
}

/// 目录里所有 `*.json` 预设（文件名排序）。
///
/// 目录不存在 = 空（这个部署没有预设，不是错误）；**单个坏文件不拖垮其余**
/// ——它只进 `errors`，调用方记日志后继续（与内置清单"坏清单退化为空"同一策略，
/// 区别是这里必须让错误可见）。
#[must_use]
pub fn load_presets_with(
    dir: &Path,
    lookup: impl Fn(&str) -> Option<String> + Copy,
) -> (Vec<McpPreset>, Vec<PresetError>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(source) => {
            return (
                Vec::new(),
                vec![PresetError::Read {
                    path: dir.to_path_buf(),
                    source,
                }],
            );
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    let mut presets = Vec::with_capacity(paths.len());
    let mut errors = Vec::new();
    for path in paths {
        // `assets/mcp/` 下还躺着非 MCP 预设的 JSON（例如 fold_vectors.json 是
        // 折叠函数的一致性向量）。没有 `transport` 键的文件不是预设，跳过；
        // 有 transport 但解析失败才算配置错误。
        if !looks_like_preset(&path) {
            continue;
        }
        match load_preset_with(&path, lookup) {
            Ok(preset) => presets.push(preset),
            Err(err) => errors.push(err),
        }
    }
    (presets, errors)
}

/// 这个文件是不是 MCP 预设：顶层对象且有 `transport`。
///
/// 目录里混放其它 JSON（一致性向量、示例数据）是常态；按"有没有 transport"
/// 区分，比按文件名约定更不容易在新增文件时误报。
fn looks_like_preset(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        // 坏 JSON：文件名带 mcp/preset 线索时按错误处理，否则当普通文件跳过。
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        return name.contains("mcp") || name.contains("preset");
    };
    value
        .as_object()
        .is_some_and(|object| object.contains_key("transport"))
}

/// [`load_presets_with`] 的生产入口（地址用真实环境变量）。
#[must_use]
pub fn load_presets(dir: &Path) -> (Vec<McpPreset>, Vec<PresetError>) {
    load_presets_with(dir, |name| std::env::var(name).ok())
}

fn validate(
    raw: RawPreset,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<McpPreset, PresetError> {
    let name = raw.name.trim().to_owned();
    if name.is_empty() {
        return Err(PresetError::MissingField { field: "name" });
    }
    if !valid_server_name(&name) {
        return Err(PresetError::InvalidName { name });
    }
    let description = raw
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_owned);
    let requires: Vec<String> = raw
        .requires
        .iter()
        .map(|need| need.trim())
        .filter(|need| !need.is_empty())
        .map(str::to_owned)
        .collect();
    let reason = raw
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned);
    // 禁用却不写理由 = 工具面静默少东西；配置错，不是"默认值"。
    if !raw.enabled && reason.is_none() {
        return Err(PresetError::DisabledWithoutReason { name });
    }
    let transport_raw = raw.transport.trim().to_owned();
    if transport_raw.is_empty() {
        return Err(PresetError::MissingField { field: "transport" });
    }
    let transport =
        McpTransport::parse(&transport_raw).ok_or_else(|| PresetError::UnknownTransport {
            name: name.clone(),
            transport: transport_raw.clone(),
        })?;
    if transport == McpTransport::Stdio {
        return Err(PresetError::UnknownTransport {
            name: name.clone(),
            transport: transport_raw,
        });
    }
    if raw.expose.is_empty() {
        return Err(PresetError::EmptyExpose { name });
    }
    let mut expose = BTreeMap::new();
    for (domain, tools) in raw.expose {
        let domain = domain.trim().to_owned();
        if domain.is_empty() {
            return Err(PresetError::EmptyDomain { name });
        }
        let mut cleaned = Vec::with_capacity(tools.len());
        for tool in tools {
            let tool = tool.trim();
            if tool.is_empty() {
                return Err(PresetError::EmptyToolName {
                    name,
                    domain: domain.clone(),
                });
            }
            cleaned.push(tool.to_owned());
        }
        expose.insert(domain, cleaned);
    }
    let default_url = raw
        .default_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned);
    if let Some(raw_url) = &default_url {
        validate_url(raw_url)?;
    }
    let url_env = raw
        .url_env
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let url = match &url_env {
        // 声明了 url_env = 部署开关：环境变量没配 = 未配置（不回落到 default_url，
        // 否则"没开"和"开了"在工具面上看起来一样）。
        Some(env_name) => {
            let value = lookup(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
            if let Some(raw_url) = &value {
                validate_url(raw_url)?;
            }
            value
        }
        None => default_url.clone(),
    };
    let tool_exposure_mode = match raw
        .tool_exposure_mode
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
    {
        None => ToolExposureMode::Summary,
        Some(mode) => {
            ToolExposureMode::parse(mode).ok_or_else(|| PresetError::UnknownExposureMode {
                name: name.clone(),
                mode: mode.to_owned(),
            })?
        }
    };
    Ok(McpPreset {
        name,
        description,
        enabled: raw.enabled,
        requires,
        reason,
        transport,
        url,
        url_env,
        default_url,
        expose,
        tool_exposure_mode,
    })
}

fn validate_url(raw: &str) -> Result<(), PresetError> {
    let parsed = url::Url::parse(raw).map_err(|_| PresetError::InvalidUrl {
        url: raw.to_owned(),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(PresetError::InvalidUrl {
            url: raw.to_owned(),
        });
    }
    Ok(())
}

/// 只保留 `expose` 里列出的工具（其余在注册时过滤掉）。
///
/// 顺序 = 服务端 `tools/list` 的顺序（模型面对工具顺序敏感，重排会让前缀缓存失效），
/// 重复名只保留第一次出现。
#[must_use]
pub fn filter_tools(preset: &McpPreset, tools: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(tools.len());
    tools
        .iter()
        .filter(|tool| preset.is_exposed(tool))
        .filter(|tool| seen.insert(tool.as_str()))
        .cloned()
        .collect()
}

// ------------------------------------------------------------------ 包清单（迁移自 dsalpha）

/// 一个迁移包的 MCP 清单：一个文件描述多个 stdio server。
///
/// 与单 server 的 [`McpPreset`] 分开：
/// - 包里的 stdio server 由**沙箱 sidecar** 启动（`ROOSTBOT_MCP_SIDECAR=1` +
///   `ROOSTBOT_MCP_SIDECAR_PACKS=<pack>`）；控制面自己不 spawn；
/// - 包清单是**只读目录**（`GET /api/v1/mcp/presets`），默认 `enabled: false`；
/// - `yfinance`（P0）用 pinned `uvx --from yfinance-mcp==…` 拉起打包好的 server；
///   其它迁移包保留 `transport` / `command` / `args` / `env` 原样，启动命令与
///   依赖见 `assets/mcp/servers/<pack>/README.md`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpPackPreset {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// 工具描述压缩策略（`summary` 默认 / `full`）。条目与单 server 预设同一套词表。
    #[serde(default)]
    pub tool_exposure_mode: Option<String>,
    /// 首次拉起 stdio server 的等待上限（秒）。uvx/npx 首次下载依赖比本机进程慢，
    /// 缺省沿用发现超时；只影响 `initialize`，后续回合的 `tools/list` 仍用短超时。
    #[serde(default)]
    pub startup_timeout_secs: Option<u64>,
    pub servers: BTreeMap<String, PackServer>,
}

impl McpPackPreset {
    /// 解析后的暴露策略（坏值在 [`validate_pack`] 就报错了，这里只会回默认）。
    #[must_use]
    pub fn exposure_mode(&self) -> ToolExposureMode {
        self.tool_exposure_mode
            .as_deref()
            .and_then(ToolExposureMode::parse)
            .unwrap_or_default()
    }

    /// 首次 `initialize` 的等待上限。
    #[must_use]
    pub fn startup_timeout(&self, discovery_timeout: Duration) -> Duration {
        self.startup_timeout_secs
            .map(Duration::from_secs)
            .filter(|timeout| !timeout.is_zero())
            .unwrap_or(discovery_timeout)
    }
}

/// 包清单里的一个 stdio / http server。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackServer {
    pub transport: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// 原样的 env 表。列表接口**只回 key 名**，不回 value（value 将来可能带 key）。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub url_env: Option<String>,
    #[serde(default)]
    pub default_url: Option<String>,
    /// 多条逻辑 server 共享同一个 stdio 进程时的进程名（缺省 = 各自起一个进程）。
    ///
    /// 同一个进程名下的条目必须 `command` / `args` / `env` 完全一致；它们各自用
    /// [`Self::expose`] 认领工具，避免同一份工具被注册多遍。
    #[serde(default)]
    pub process: Option<String>,
    /// 只把这些工具注册进工具面；空 = 服务端 `tools/list` 全量（迁移包兼容）。
    #[serde(default)]
    pub expose: Vec<String>,
}

macro_rules! pack_manifest {
    ($pack:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/mcp/",
            $pack,
            ".json"
        ))
    };
}

/// 5 个带 `mcp.json` 的迁移包；另外 4 个（deliverables / research / service /
/// trading-desk）是纯技能包，没有 MCP server。
pub const PACK_MANIFEST_SOURCES: &[(&str, &str)] = &[
    ("a-share", pack_manifest!("a-share")),
    ("alternative_data", pack_manifest!("alternative_data")),
    (
        "langalpha_market_data",
        pack_manifest!("langalpha_market_data"),
    ),
    ("sec-filings", pack_manifest!("sec-filings")),
    ("yfinance", pack_manifest!("yfinance")),
    ("quant-mcp", pack_manifest!("quant-mcp")),
];

static PACKS: OnceLock<Result<Vec<McpPackPreset>, String>> = OnceLock::new();

/// 解析后的 5 个包清单（只解析一次）。坏资产回错误，不静默跳过。
///
/// # Errors
///
/// `assets/mcp/<pack>.json` 不是合法 JSON、含未知字段或 server 形状不对。
pub fn bundled_packs() -> Result<&'static [McpPackPreset], String> {
    match PACKS.get_or_init(|| {
        PACK_MANIFEST_SOURCES
            .iter()
            .map(|(pack, raw)| {
                let manifest: McpPackPreset = serde_json::from_str(raw)
                    .map_err(|err| format!("assets/mcp/{pack}.json 不合法: {err}"))?;
                validate_pack(manifest)
                    .map_err(|err| format!("assets/mcp/{pack}.json 不合法: {err}"))
            })
            .collect()
    }) {
        Ok(packs) => Ok(packs.as_slice()),
        Err(err) => Err(err.clone()),
    }
}

/// 按规范名查一个包清单（`plugin_catalog` 用它翻译 `requires`）。
#[must_use]
pub fn bundled_pack(name: &str) -> Option<&'static McpPackPreset> {
    bundled_packs().ok()?.iter().find(|pack| pack.name == name)
}

fn validate_pack(raw: McpPackPreset) -> Result<McpPackPreset, PresetError> {
    let name = raw.name.trim().to_owned();
    if name.is_empty() {
        return Err(PresetError::MissingField { field: "name" });
    }
    if !valid_server_name(&name) {
        return Err(PresetError::InvalidName { name });
    }
    if raw.servers.is_empty() {
        return Err(PresetError::MissingField { field: "servers" });
    }
    let reason = raw
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned);
    if !raw.enabled && reason.is_none() {
        return Err(PresetError::DisabledWithoutReason { name });
    }
    let requires: Vec<String> = raw
        .requires
        .iter()
        .map(|need| need.trim())
        .filter(|need| !need.is_empty())
        .map(str::to_owned)
        .collect();
    if let Some(mode) = raw.tool_exposure_mode.as_deref()
        && ToolExposureMode::parse(mode).is_none()
    {
        return Err(PresetError::UnknownExposureMode {
            name,
            mode: mode.to_owned(),
        });
    }
    // 共享进程的条目必须真的能用同一个进程：command/args/env 不一致时静默让
    // 第一条赢，会把"配置写错了"表现成"少了一半工具"。
    let mut processes: BTreeMap<&str, (&str, &PackServer)> = BTreeMap::new();
    for (server, spec) in &raw.servers {
        let Some(process) = spec.process.as_deref() else {
            continue;
        };
        let process = process.trim();
        if process.is_empty() {
            return Err(PresetError::InvalidPackServer {
                pack: name.clone(),
                server: server.clone(),
                message: "process 为空".to_owned(),
            });
        }
        if let Some((first_server, first)) = processes.get(process) {
            if first.command != spec.command || first.args != spec.args || first.env != spec.env {
                return Err(PresetError::InvalidPackServer {
                    pack: name.clone(),
                    server: server.clone(),
                    message: format!(
                        "与 {first_server} 共享 process {process:?}，但 command/args/env 不一致"
                    ),
                });
            }
        } else {
            processes.insert(process, (server.as_str(), spec));
        }
    }
    // 结束对 `raw.servers` 的借用，下面才能把它 move 进返回值。
    drop(processes);
    for (server, spec) in &raw.servers {
        let invalid = |message: &str| PresetError::InvalidPackServer {
            pack: name.clone(),
            server: server.clone(),
            message: message.to_owned(),
        };
        if server.trim().is_empty() {
            return Err(invalid("server 名为空"));
        }
        match spec.transport.as_str() {
            // 控制面不 spawn stdio：这里只校验"启动它需要 command"。
            "stdio" if spec.command.is_none() => return Err(invalid("stdio 需要 command")),
            "http" | "sse"
                if spec.url.is_none() && spec.url_env.is_none() && spec.default_url.is_none() =>
            {
                return Err(invalid("http/sse 需要 url / url_env / default_url"));
            }
            "stdio" | "http" | "sse" => {}
            other => return Err(invalid(&format!("未知 transport: {other}"))),
        }
    }
    Ok(McpPackPreset {
        name,
        description: raw
            .description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .map(str::to_owned),
        enabled: raw.enabled,
        requires,
        reason,
        tool_exposure_mode: raw.tool_exposure_mode,
        startup_timeout_secs: raw.startup_timeout_secs,
        servers: raw.servers,
    })
}

// ------------------------------------------------------------------ 列表视图

/// `GET /api/v1/mcp/presets` 的一行：单 server 预设与包清单统一成这个形状。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresetView {
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    /// `http` / `sse` / `stdio`；多个 server 的包混用传输时是 `mixed`。
    pub transport: String,
    pub requires: Vec<String>,
    /// 为什么它当前不进工具面；`None` = 会注册。
    pub disabled_reason: Option<String>,
    pub servers: Vec<PresetServerView>,
}

/// 列表里公开的 server 字段：**不回 env 的 value，也不回解析后的 url**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PresetServerView {
    pub name: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    /// env 的 key 名（值可能含 key，永不外传）。
    pub env_keys: Vec<String>,
    pub url_env: Option<String>,
    pub default_url: Option<String>,
}

/// 单 server 预设 → 列表行。
#[must_use]
pub fn preset_view(preset: &McpPreset) -> PresetView {
    PresetView {
        name: preset.name.clone(),
        description: preset.description.clone(),
        enabled: preset.enabled,
        transport: preset.transport.as_str().to_owned(),
        requires: preset.requires.clone(),
        disabled_reason: preset.disabled_reason(),
        servers: vec![PresetServerView {
            name: preset.name.clone(),
            transport: preset.transport.as_str().to_owned(),
            command: None,
            args: Vec::new(),
            env_keys: Vec::new(),
            url_env: preset.url_env.clone(),
            default_url: preset.default_url.clone(),
        }],
    }
}

/// sidecar 总开关（issue #87）：显式 `ROOSTBOT_MCP_SIDECAR=1` 才启用。
///
/// 默认关闭：a-share 首次启动要 uvx 下载 ~150MB，不能在一个普通部署里静默发生。
/// 部署方明确打开后，`ROOSTBOT_MCP_SIDECAR_PACKS`（默认 `a-share`）选择要桥接的包。
pub const MCP_SIDECAR_ENV: &str = "ROOSTBOT_MCP_SIDECAR";
/// 要桥接的包名（逗号分隔，默认 `a-share`）。
pub const MCP_SIDECAR_PACKS_ENV: &str = "ROOSTBOT_MCP_SIDECAR_PACKS";

/// sidecar 开关是否打开。
#[must_use]
pub fn sidecar_gate_on() -> bool {
    matches!(
        std::env::var(MCP_SIDECAR_ENV)
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// 这个包是否选中走 sidecar（有 stdio server + 在包名单里 + 总开关开）。
#[must_use]
pub fn sidecar_pack_selected(pack: &McpPackPreset) -> bool {
    if !sidecar_gate_on() {
        return false;
    }
    if !pack
        .servers
        .values()
        .any(|server| server.transport == "stdio")
    {
        return false;
    }
    let selected = std::env::var(MCP_SIDECAR_PACKS_ENV).unwrap_or_else(|_| "a-share".to_owned());
    selected
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .any(|name| name == pack.name)
}

/// 包清单 → 列表行。
#[must_use]
pub fn pack_view(pack: &McpPackPreset) -> PresetView {
    let mut transports: Vec<&str> = pack
        .servers
        .values()
        .map(|server| server.transport.as_str())
        .collect();
    transports.sort_unstable();
    transports.dedup();
    PresetView {
        name: pack.name.clone(),
        description: pack.description.clone(),
        enabled: pack.enabled || sidecar_pack_selected(pack),
        transport: if transports.len() == 1 {
            transports[0].to_owned()
        } else {
            "mixed".to_owned()
        },
        requires: pack.requires.clone(),
        disabled_reason: (!(pack.enabled || sidecar_pack_selected(pack))).then(|| {
            pack.reason
                .clone()
                .unwrap_or_else(|| "disabled by preset".to_owned())
        }),
        servers: pack
            .servers
            .iter()
            .map(|(name, server)| PresetServerView {
                name: name.clone(),
                transport: server.transport.clone(),
                command: server.command.clone(),
                args: server.args.clone(),
                env_keys: server.env.keys().cloned().collect(),
                url_env: server.url_env.clone(),
                default_url: server.default_url.clone(),
            })
            .collect(),
    }
}

/// 目录里的单 server 预设 + 编进二进制的包清单，按名字排序（幂等）。
///
/// 包清单文件没有顶层 `transport`，[`load_presets`] 会把它们跳过；两边不会撞名，
/// 万一同名以磁盘预设为准（运维显式覆盖）。
///
/// # Errors
///
/// 包清单解析失败（`assets/mcp/<pack>.json` 是构建期资产，坏了是 bug）。
pub fn list_views() -> Result<Vec<PresetView>, String> {
    let dir = presets_dir();
    let (presets, errors) = load_presets(&dir);
    for error in &errors {
        tracing::error!(
            dir = %dir.display(),
            error = %error,
            "预设 MCP 配置错误；该预设不出现在列表/工具面"
        );
    }
    let mut views: Vec<PresetView> = presets.iter().map(preset_view).collect();
    for pack in bundled_packs()? {
        if !views.iter().any(|view| view.name == pack.name) {
            views.push(pack_view(pack));
        }
    }
    views.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(views)
}

// ------------------------------------------------------------------ 发现与注册

/// 预设工具发现的超时。
///
/// 比 OAuth 的 20s 保守：装配工具面发生在**回合内**，而 sidecar 是本机/内网进程，
/// 5s 还连不上就是没起——把回合拖 20s 换不来任何东西。
pub const PRESET_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// 沙箱 stdio sidecar 的发现超时：daemon 首次 `initialize` 后把回复写进
/// `out/<id>.json` 可能比 HTTP 发现慢；5s 会把一次正常的首查当成整 server 失败。
pub const SIDECAR_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

/// 一个准备注册的工具：模型看到的名字 vs 服务端认的名字。
#[derive(Debug, Clone, PartialEq)]
pub struct PresetToolDraft {
    /// 工具面上的签名；名字是 `<preset>__<tool>`。
    pub spec: ToolSpec,
    /// 服务端 `tools/call` 认的原始工具名（不发折叠名/前缀名）。
    pub remote_name: String,
}

/// 一次成功注册的结果（日志与诊断用）。
#[derive(Debug, Clone)]
pub struct PresetRegistration {
    /// 预设名（工具名前缀）。
    pub preset: String,
    /// 实际连的地址。
    pub url: String,
    /// 过滤后的工具。
    pub tools: Vec<PresetToolDraft>,
    /// `tools/list` 里有、但不在 `expose` 里被过滤掉的工具名（诊断：是"没暴露"还是
    /// "上游改名了"）。
    pub filtered_out: Vec<String>,
}

impl PresetRegistration {
    /// 进工具面的名字（`<preset>__<tool>`，服务端顺序）。
    #[must_use]
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools
            .iter()
            .map(|tool| tool.spec.name.as_str())
            .collect()
    }
}

/// 拉一轮 `tools/list`（复用 OAuth 的 [`McpToolDiscovery`] 边界，不另写第二套握手）。
///
/// 地址未配置 → [`PresetError::Unconfigured`]：调用方应当**不注册**，不要硬连
/// `default_url`。
pub async fn discover_tools(
    preset: &McpPreset,
    discovery: &dyn McpToolDiscovery,
) -> Result<Vec<SnapshotToolDraft>, PresetError> {
    let Some(url) = preset.url.as_deref() else {
        return Err(PresetError::Unconfigured {
            name: preset.name.clone(),
        });
    };
    // 空 token：预设是公开/内网数据源，`HttpMcpDiscovery` 不会发半截 Bearer 头。
    discovery
        .discover(url, "")
        .await
        .map_err(|err| PresetError::Discovery {
            name: preset.name.clone(),
            message: err.to_string(),
        })
}

/// 注册一个预设：`tools/list` → [`filter_tools`] → 工具签名。
///
/// `Ok(None)` = **地址未配置，不注册**（能力关闭，不是错误）。
pub async fn register_preset(
    preset: &McpPreset,
    discovery: &dyn McpToolDiscovery,
) -> Result<Option<PresetRegistration>, PresetError> {
    if !preset.enabled {
        return Ok(None);
    }
    if !preset.is_configured() {
        return Ok(None);
    }
    let drafts = discover_tools(preset, discovery).await?;
    let names: Vec<String> = drafts.iter().map(|draft| draft.name.clone()).collect();
    let kept = filter_tools(preset, &names);
    let filtered_out = names
        .iter()
        .filter(|name| !kept.contains(name))
        .cloned()
        .collect();
    let by_name: BTreeMap<&str, &SnapshotToolDraft> = drafts
        .iter()
        .map(|draft| (draft.name.as_str(), draft))
        .collect();
    let mut tools = Vec::with_capacity(kept.len());
    for name in kept {
        let Some(draft) = by_name.get(name.as_str()) else {
            continue;
        };
        tools.push(PresetToolDraft {
            spec: ToolSpec {
                name: direct_tool_name(&preset.name, &name),
                description: preset.tool_exposure_mode.describe(&draft.description),
                parameters: parameters_of(&draft.schema),
            },
            remote_name: name,
        });
    }
    Ok(Some(PresetRegistration {
        preset: preset.name.clone(),
        url: preset.url.clone().unwrap_or_default(),
        tools,
        filtered_out,
    }))
}

/// 预设工具的执行体：`call()` = 一次 `initialize` → `tools/call`。
///
/// 与 [`crate::mcp_direct::McpDirectTool`] 的唯一区别是"地址从哪来"（预设文件 /
/// 工作区快照）与"没有 vault header"；HTTP 出口与解包复用同一条实现。
#[derive(Debug)]
pub struct PresetMcpTool {
    server: String,
    spec: ToolSpec,
    url: String,
    remote_name: String,
    requires_approval: bool,
}

impl PresetMcpTool {
    /// 从注册结果造一个工具。
    #[must_use]
    pub fn new(server: &str, url: &str, draft: &PresetToolDraft, requires_approval: bool) -> Self {
        Self {
            server: server.to_owned(),
            spec: draft.spec.clone(),
            url: url.to_owned(),
            remote_name: draft.remote_name.clone(),
            requires_approval,
        }
    }
}

#[async_trait]
impl Tool for PresetMcpTool {
    fn mcp_server_name(&self) -> Option<&str> {
        Some(&self.server)
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn requires_approval(&self) -> bool {
        self.requires_approval
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        // 远端 server 的 `inputSchema` 在本地先校验：坏参数不出门。
        crate::mcp_args::validate_mcp_arguments(&self.spec.name, &self.spec.parameters, &args)?;
        let text = remote_tool_call(&self.url, &self.remote_name, args)
            .await
            .map_err(ToolError::from)?;
        Ok(ToolOutput::text(bound_result(text)))
    }
}

/// 预设结果没有工作区可落盘，超上限就截断并说明（不假装完整）。
fn bound_result(text: String) -> String {
    if text.len() <= RESULT_MAX_BYTES {
        return text;
    }
    let mut cut = RESULT_MAX_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n…（结果 {} 字节，超过 {} 字节上限已截断；预设 MCP 暂不落盘）",
        &text[..cut],
        text.len(),
        RESULT_MAX_BYTES
    )
}

/// 把目录里的预设接进工具面（生产入口，`attach_direct_tools` 尾部调用）。
///
/// - 预设目录 = [`presets_dir`]；坏预设记 `error` 后**只跳过它自己**；
/// - 地址未配置 → 零网络、零工具（连 `default_url` 都不拨）；
/// - 地址配了 → 拉一次 `tools/list`（[`PRESET_DISCOVERY_TIMEOUT`]）。
#[must_use]
pub async fn attach_configured(
    registry: ToolRegistry,
    requires_approval: bool,
    sandbox: Option<&SidecarSandbox>,
    telemetry: &roostbot_telemetry::Telemetry,
) -> ToolRegistry {
    let dir = presets_dir();
    let (presets, errors) = load_presets(&dir);
    for error in errors {
        tracing::error!(
            dir = %dir.display(),
            error = %error,
            "预设 MCP 配置错误；该预设不注册"
        );
    }
    let discovery = HttpMcpDiscovery::with_timeout(PRESET_DISCOVERY_TIMEOUT);
    let registry =
        attach_presets(registry, &presets, &discovery, requires_approval, telemetry).await;
    // Pack manifests may carry HTTP servers too (the quant-mcp umbrella). The
    // stdio sidecar path below handles only stdio; HTTP servers are ordinary
    // presets once their URL is configured.
    let registry = attach_http_packs(registry, &discovery, requires_approval, telemetry).await;
    attach_sidecar_packs(registry, requires_approval, sandbox).await
}

/// Register the HTTP servers from bundled packs as ordinary presets.
///
/// A pack is also the install/display unit for a multi-server plugin. Its HTTP
/// members need no sidecar, so they join the control plane directly; stdio
/// members remain the sidecar's job. A server without a configured URL is
/// skipped (the same "no guessing a port" rule as single presets).
pub async fn attach_http_packs(
    registry: ToolRegistry,
    discovery: &dyn McpToolDiscovery,
    requires_approval: bool,
    telemetry: &roostbot_telemetry::Telemetry,
) -> ToolRegistry {
    let Ok(packs) = bundled_packs() else {
        return registry;
    };
    let mut presets = Vec::new();
    for pack in packs {
        for (server_name, spec) in &pack.servers {
            if spec.transport != "http" && spec.transport != "sse" {
                continue;
            }
            let url = spec
                .url_env
                .as_deref()
                .and_then(|env| std::env::var(env).ok())
                .or_else(|| spec.default_url.clone());
            let Some(url) = url else {
                continue;
            };
            let name = if pack.servers.len() == 1 {
                pack.name.clone()
            } else {
                format!("{}__{}", pack.name, server_name)
            };
            let mut expose = BTreeMap::new();
            if spec.expose.is_empty() {
                expose.insert("all".to_owned(), vec!["*".to_owned()]);
            } else {
                expose.insert("all".to_owned(), spec.expose.clone());
            }
            presets.push(McpPreset {
                name,
                description: pack.description.clone(),
                enabled: pack.enabled,
                requires: pack.requires.clone(),
                reason: pack.reason.clone(),
                transport: if spec.transport == "sse" {
                    McpTransport::Sse
                } else {
                    McpTransport::Http
                },
                url: Some(url),
                url_env: spec.url_env.clone(),
                default_url: spec.default_url.clone(),
                expose,
                tool_exposure_mode: pack.exposure_mode(),
            });
        }
    }
    attach_presets(registry, &presets, discovery, requires_approval, telemetry).await
}

/// 把选中的包清单 stdio server 通过**沙箱内** daemon 接进工具面。
///
/// 生产入口：只有 `ROOSTBOT_MCP_SIDECAR=1` 且本回合有沙箱 `ExecServer` 才动作。
/// 没有执行面时不启动任何进程（控制面不会 spawn MCP 子进程）。
#[must_use]
pub async fn attach_sidecar_packs(
    registry: ToolRegistry,
    requires_approval: bool,
    sandbox: Option<&SidecarSandbox>,
) -> ToolRegistry {
    if !sidecar_gate_on() {
        return registry;
    }
    let Some(sandbox) = sandbox else {
        tracing::warn!(
            "ROOSTBOT_MCP_SIDECAR=1，但本回合没有沙箱执行面（ExecServer）；不启动 sidecar"
        );
        return registry;
    };
    let Ok(packs) = bundled_packs() else {
        return registry;
    };
    attach_sidecar_packs_with(
        registry,
        packs,
        sandbox,
        global_bridge_manager(),
        None,
        requires_approval,
        SIDECAR_DISCOVERY_TIMEOUT,
    )
    .await
}

/// 一个沙箱 stdio 进程：桥 + 首次 `tools/list` 的草稿。
type SidecarProcessBridge = (Arc<SandboxStdioBridge>, Vec<SnapshotToolDraft>);

/// 测试/嵌入用：指定沙箱执行面、manager 与命令覆盖（E2E 用假 server，不拉 uvx）。
#[must_use]
pub async fn attach_sidecar_packs_with(
    registry: ToolRegistry,
    packs: &[McpPackPreset],
    sandbox: &SidecarSandbox,
    manager: &StdioBridgeManager,
    command_override: Option<(&str, &[String])>,
    requires_approval: bool,
    discovery_timeout: Duration,
) -> ToolRegistry {
    for pack in packs {
        if command_override.is_none() && !sidecar_pack_selected(pack) {
            continue;
        }
        let exposure = pack.exposure_mode();
        // 首次 `initialize` 允许更久（uvx/npx 首次要下载依赖）；后续回合的
        // `tools/list` 仍用 `discovery_timeout`。
        let startup_timeout = pack.startup_timeout(discovery_timeout);
        // 同一 `process` 下的条目共享一次启动与一次 `tools/list`。键带包名，
        // 避免两个包用同名 process 时误共享。
        let mut processes: BTreeMap<String, Result<SidecarProcessBridge, String>> = BTreeMap::new();
        for (server_name, spec) in &pack.servers {
            if spec.transport != "stdio" {
                continue;
            }
            let (command, args) = match command_override {
                Some((command, args)) => (command.to_owned(), args.to_vec()),
                None => match spec.command.as_deref() {
                    Some(command) => (command.to_owned(), spec.args.clone()),
                    None => continue,
                },
            };
            let key = match spec
                .process
                .as_deref()
                .map(str::trim)
                .filter(|process| !process.is_empty())
            {
                Some(process) => format!("{}/process:{process}", pack.name),
                None => format!("{}/{}", pack.name, server_name),
            };
            if !processes.contains_key(&key) {
                let started = async {
                    let bridge = manager
                        .get_or_start(sandbox, &key, &command, &args, &spec.env)
                        .await
                        .map_err(|error| error.to_string())?;
                    let drafts = bridge
                        .tools_list_with_startup(discovery_timeout, startup_timeout)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok((bridge, drafts))
                }
                .await;
                if let Err(error) = &started {
                    tracing::error!(
                        pack = %pack.name,
                        server = %server_name,
                        %error,
                        "沙箱 stdio sidecar 启动/发现失败；跳过这个 server（不影响其他工具）"
                    );
                }
                processes.insert(key.clone(), started);
            }
            let Some(Ok((bridge, drafts))) = processes.get(&key) else {
                continue;
            };
            let exposed: Vec<&SnapshotToolDraft> = if spec.expose.is_empty() {
                drafts.iter().collect()
            } else {
                drafts
                    .iter()
                    .filter(|draft| spec.expose.contains(&draft.name))
                    .collect()
            };
            for missing in spec.expose.iter().filter(|tool| {
                !drafts
                    .iter()
                    .any(|draft| draft.name.as_str() == tool.as_str())
            }) {
                tracing::warn!(
                    pack = %pack.name,
                    server = %server_name,
                    tool = %missing,
                    "manifest expose 的工具不在服务端 tools/list 里；跳过（上游改名？）"
                );
            }
            let filtered_out = drafts.len() - exposed.len();
            let mut registered = 0_usize;
            for draft in exposed {
                let name = direct_tool_name(&pack.name, &draft.name);
                if registry.get(&name).is_some() {
                    continue;
                }
                let tool = SandboxMcpTool::new(
                    &pack.name,
                    ToolSpec {
                        name,
                        description: exposure.describe(&draft.description),
                        parameters: parameters_of(&draft.schema),
                    },
                    Arc::clone(bridge),
                    draft.name.clone(),
                    requires_approval,
                );
                registry.register(Arc::new(tool));
                registered += 1;
            }
            if registered == 0 {
                tracing::warn!(
                    pack = %pack.name,
                    server = %server_name,
                    filtered_out,
                    "沙箱 stdio sidecar 没有注册任何工具；检查 expose 与 tools/list"
                );
            } else {
                tracing::info!(
                    pack = %pack.name,
                    server = %server_name,
                    registered,
                    filtered_out,
                    "沙箱 stdio sidecar 已接入工具面"
                );
            }
        }
    }
    registry
}

/// 把一组已解析的预设接进工具面（测试/自定义目录用）。
///
/// `telemetry` 只用于 `mcp_discovery_failures_total{server}`：预设的发现失败是
/// 每回合装配时的常态错误（端点抖动 / 配置写错），必须能从指标里看见；注意
/// 这里**不**把「未配置 URL / 能力关闭」算作失败（那是正常降级）。
pub async fn attach_presets(
    registry: ToolRegistry,
    presets: &[McpPreset],
    discovery: &dyn McpToolDiscovery,
    requires_approval: bool,
    telemetry: &roostbot_telemetry::Telemetry,
) -> ToolRegistry {
    for preset in presets {
        let registration = match register_preset(preset, discovery).await {
            Ok(Some(registration)) => registration,
            Ok(None) => {
                tracing::debug!(
                    preset = %preset.name,
                    disabled_reason = preset.disabled_reason().unwrap_or_default(),
                    "预设不注册（能力关闭）"
                );
                continue;
            }
            Err(error) => {
                tracing::error!(
                    preset = %preset.name,
                    error = %error,
                    "预设 MCP 不可用；跳过这个 server"
                );
                // `server` label 是预设名（配置目录里的有限集合，不是用户输入）。
                telemetry.mcp_discovery_failure(&preset.name);
                continue;
            }
        };
        let mut registered = 0_usize;
        for draft in &registration.tools {
            let name = draft.spec.name.clone();
            if registry.get(&name).is_some() {
                tracing::warn!(
                    tool = %name,
                    preset = %preset.name,
                    "预设工具与已有工具同名；跳过（不覆盖）"
                );
                continue;
            }
            registry.register(Arc::new(PresetMcpTool::new(
                &registration.preset,
                &registration.url,
                draft,
                requires_approval,
            )));
            registered += 1;
        }
        if registration.tools.is_empty() {
            // `expose` 与上游 `tools/list` 一个都对不上：最可能是工具名写错了
            // （上游改名 / 抄了别的集成）。不静默——工具面里凭空少一批工具最难查。
            tracing::warn!(
                preset = %preset.name,
                url = %registration.url,
                exposed = preset.exposed_count(),
                upstream = registration.filtered_out.len(),
                "预设 expose 与上游 tools/list 对不上：一个工具都没注册（名字改过？）"
            );
        }
        tracing::info!(
            preset = %preset.name,
            url = %registration.url,
            registered,
            filtered_out = registration.filtered_out.len(),
            "预设 MCP 已注册"
        );
    }
    registry
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use tempfile::TempDir;

    use super::*;

    const VALID: &str = r#"{
      "name": "astock-data",
      "transport": "http",
      "url_env": "ROOSTBOT_ASTOCK_MCP_URL",
      "default_url": "http://127.0.0.1:50052/mcp",
      "expose": {
        "market": ["get_a_realtime", "get_a_hist"],
        "fundamental": ["get_a_financials"]
      },
      "tool_exposure_mode": "summary"
    }"#;

    fn write(dir: &TempDir, name: &str, body: &str) -> PathBuf {
        let path = dir.path().join(name);
        let mut file = std::fs::File::create(&path).expect("写临时 preset");
        file.write_all(body.as_bytes()).expect("写临时 preset");
        path
    }

    /// 1) 合法文件：字段齐全、URL 来自 `url_env`。
    #[test]
    fn parses_valid_preset_and_applies_env_override() {
        let dir = TempDir::new().expect("临时目录");
        let path = write(&dir, "ok.json", VALID);
        let preset = load_preset_with(&path, |name| {
            (name == "ROOSTBOT_ASTOCK_MCP_URL").then(|| "http://10.0.0.2:50052/mcp".to_owned())
        })
        .expect("合法 preset");
        assert_eq!(preset.name, "astock-data");
        assert_eq!(preset.transport, McpTransport::Http);
        assert_eq!(preset.url.as_deref(), Some("http://10.0.0.2:50052/mcp"));
        assert_eq!(preset.url_env.as_deref(), Some("ROOSTBOT_ASTOCK_MCP_URL"));
        assert_eq!(
            preset.default_url.as_deref(),
            Some("http://127.0.0.1:50052/mcp")
        );
        assert_eq!(preset.exposed_count(), 3);
        assert_eq!(preset.domain_of("get_a_financials"), Some("fundamental"));
        assert!(preset.is_configured());
        assert_eq!(preset.tool_exposure_mode, ToolExposureMode::Summary);
    }

    /// 2) 缺字段：`name` / `transport` / `expose` 各自报错，不猜默认值。
    #[test]
    fn rejects_missing_fields() {
        let dir = TempDir::new().expect("临时目录");
        let no_name = r#"{"transport":"http","expose":{"market":["a"]}}"#;
        let err = load_preset_with(&write(&dir, "no-name.json", no_name), |_| None)
            .expect_err("缺 name 必须报错");
        assert!(matches!(err, PresetError::Json { .. }), "{err}");

        let no_transport = r#"{"name":"x","expose":{"market":["a"]}}"#;
        assert!(
            load_preset_with(&write(&dir, "no-transport.json", no_transport), |_| None).is_err()
        );

        let no_expose = r#"{"name":"x","transport":"http"}"#;
        let err = load_preset_with(&write(&dir, "no-expose.json", no_expose), |_| None)
            .expect_err("空 expose 必须报错");
        assert!(matches!(err, PresetError::EmptyExpose { .. }), "{err}");
    }

    /// 3) 未知 transport（含 stdio）一律拒绝。
    #[test]
    fn rejects_unknown_transport() {
        let dir = TempDir::new().expect("临时目录");
        for transport in ["websocket", "stdio"] {
            let body =
                format!(r#"{{"name":"x","transport":"{transport}","expose":{{"market":["a"]}}}}"#);
            let err = load_preset_with(&write(&dir, "t.json", &body), |_| None)
                .expect_err("未知 transport 必须报错");
            assert!(
                matches!(err, PresetError::UnknownTransport { .. }),
                "{transport}: {err}"
            );
        }
    }

    /// 4) URL 未配置（声明了 url_env、环境变量为空）：解析成功但 `url: None`，
    ///    调用方据此**不注册**——不回落到 default_url。
    #[test]
    fn unconfigured_url_stays_none() {
        let dir = TempDir::new().expect("临时目录");
        let path = write(&dir, "ok.json", VALID);
        for lookup in [(|_: &str| None) as fn(&str) -> Option<String>, |_: &str| {
            Some("   ".to_owned())
        }] {
            let preset = load_preset_with(&path, lookup).expect("合法 preset（未配置地址）");
            assert_eq!(preset.url, None, "未配置 URL 必须是 None");
            assert!(!preset.is_configured());
            // default_url 仍然记着"该连哪"，只是不作为开关。
            assert_eq!(
                preset.default_url.as_deref(),
                Some("http://127.0.0.1:50052/mcp")
            );
        }

        // 没有 url_env、也没有 default_url → 同样未配置。
        let bare = r#"{"name":"x","transport":"http","expose":{"market":["a"]}}"#;
        let preset = load_preset_with(&write(&dir, "bare.json", bare), |_| None).expect("合法");
        assert_eq!(preset.url, None);
    }

    /// 5) 没声明 url_env 时用 default_url（本机固定地址的场景）。
    #[test]
    fn uses_default_url_when_no_env_declared() {
        let dir = TempDir::new().expect("临时目录");
        let body = r#"{
          "name": "local",
          "transport": "sse",
          "default_url": "http://127.0.0.1:9000/mcp",
          "expose": {"market": ["a"]}
        }"#;
        let preset = load_preset_with(&write(&dir, "local.json", body), |_| None).expect("合法");
        assert_eq!(preset.transport, McpTransport::Sse);
        assert_eq!(preset.url.as_deref(), Some("http://127.0.0.1:9000/mcp"));
        assert_eq!(preset.tool_exposure_mode, ToolExposureMode::Summary);
    }

    /// 6) 其它非法形状：未知 exposure_mode、非 http(s) 地址、空工具名、未知字段。
    #[test]
    fn rejects_bad_shapes() {
        let dir = TempDir::new().expect("临时目录");
        let cases = [
            r#"{"name":"x","transport":"http","expose":{"m":["a"]},"tool_exposure_mode":"tiny"}"#,
            r#"{"name":"x","transport":"http","default_url":"ftp://h/mcp","expose":{"m":["a"]}}"#,
            r#"{"name":"x","transport":"http","default_url":"/relative","expose":{"m":["a"]}}"#,
            r#"{"name":"x","transport":"http","expose":{"m":[" "]}}"#,
            r#"{"name":"x","transport":"http","expose":{"m":["a"]},"expsoe":{}}"#,
            r#"{"name":"Bad Name","transport":"http","expose":{"m":["a"]}}"#,
        ];
        for body in cases {
            assert!(
                load_preset_with(&write(&dir, "bad.json", body), |_| None).is_err(),
                "应报错: {body}"
            );
        }
    }

    /// 7) filter 命中：只留 expose 里的，顺序跟服务端一致。
    #[test]
    fn filter_tools_keeps_exposed_in_server_order() {
        let dir = TempDir::new().expect("临时目录");
        let preset = load_preset_with(&write(&dir, "ok.json", VALID), |_| None).expect("合法");
        let tools: Vec<String> = [
            "get_a_hist",
            "get_a_trade_universe",
            "get_a_financials",
            "get_a_realtime",
            "get_a_realtime",
            "get_a_market_snapshot",
        ]
        .iter()
        .map(|tool| (*tool).to_owned())
        .collect();
        assert_eq!(
            filter_tools(&preset, &tools),
            vec!["get_a_hist", "get_a_financials", "get_a_realtime"]
        );
    }

    /// 8) filter 不命中：`expose` 全都不在服务端清单里 → 空（不凭空造工具）。
    #[test]
    fn filter_tools_returns_empty_when_nothing_matches() {
        let dir = TempDir::new().expect("临时目录");
        let preset = load_preset_with(&write(&dir, "ok.json", VALID), |_| None).expect("合法");
        let tools: Vec<String> = ["get_a_limit_up_pool", "get_a_option_greeks"]
            .iter()
            .map(|tool| (*tool).to_owned())
            .collect();
        assert!(filter_tools(&preset, &tools).is_empty());
        assert!(filter_tools(&preset, &[]).is_empty());
    }

    /// 9) 仓库里的真资产能被这个解析器接受，且过滤 47 个工具后只剩 expose 的 8 个。
    #[test]
    fn repo_asset_parses_and_exposes_eight_tools() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/mcp/astock-data.json");
        let preset = load_preset(&path).expect("assets/mcp/astock-data.json 必须合法");
        assert_eq!(preset.name, "astock-data");
        assert_eq!(preset.transport, McpTransport::Http);
        assert_eq!(preset.exposed_count(), 8);
        let all: Vec<String> = ALL_TOOLS.iter().map(|tool| (*tool).to_owned()).collect();
        let kept = filter_tools(&preset, &all);
        assert_eq!(kept.len(), 8, "{kept:?}");
        assert!(kept.contains(&"get_a_realtime".to_owned()));
        assert!(kept.contains(&"get_a_financial_statements".to_owned()));
        assert!(!kept.contains(&"get_a_limit_up_pool".to_owned()));
    }

    /// 10) 目录加载：坏文件不拖垮好的，错误单独回。
    #[test]
    fn directory_load_isolates_bad_files() {
        let dir = TempDir::new().expect("临时目录");
        write(&dir, "good.json", VALID);
        // 没有 transport 的 JSON 不是预设（例如目录里的一致性向量），跳过不报错。
        write(&dir, "notes.json", r#"{"name":"x"}"#);
        // 有 transport 但缺字段才是配置错误。
        write(&dir, "bad.json", r#"{"transport":"http"}"#);
        write(&dir, "notes.txt", "不是预设");
        let (presets, errors) = load_presets_with(dir.path(), |_| None);
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "astock-data");
        assert_eq!(errors.len(), 1, "只有 bad.json 应报错: {errors:?}");
        // 目录不存在 = 空，不是错误。
        let missing = dir.path().join("nope");
        let (presets, errors) = load_presets_with(&missing, |_| None);
        assert!(presets.is_empty() && errors.is_empty());
    }

    /// astock-data-mcp 的 47 个工具（`server.py` 里 `@tool(...)` 的真实注册名）。
    const ALL_TOOLS: &[&str] = &[
        "get_a_realtime",
        "get_a_hist",
        "get_a_time_info",
        "get_a_indices",
        "get_a_north_flow",
        "get_a_search",
        "get_a_financials",
        "get_a_intraday",
        "get_a_reports",
        "get_a_industry_reports",
        "download_report_pdf",
        "get_a_eps_forecast",
        "get_a_hot_reason",
        "get_a_north_flow_minute",
        "get_a_concept_blocks",
        "get_a_fund_flow_minute",
        "get_a_dragon_tiger",
        "get_a_lockup_expiry",
        "get_a_industry_rank",
        "get_a_daily_dragon_tiger",
        "get_a_margin",
        "get_a_block_trade",
        "get_a_holder_num",
        "get_a_dividend",
        "get_a_fund_flow_120d",
        "get_a_news",
        "get_a_mootdx_finance",
        "get_a_mootdx_f10",
        "get_a_stock_info",
        "get_a_financial_statements",
        "get_a_announcements",
        "get_a_limit_up_pool",
        "get_a_broken_board",
        "get_a_limit_down_pool",
        "get_a_yesterday_zt",
        "get_a_zt_reason",
        "get_a_board_emotion",
        "get_a_option_codes",
        "get_a_option_tquote",
        "get_a_option_greeks",
        "get_a_irm_qa",
        "get_a_hot_rank",
        "get_a_em_hot_rank",
        "get_a_hot_concept",
        "research_reports",
        "get_a_market_snapshot",
        "get_a_trade_universe",
    ];

    // ------------------------------------------------------------------ ④ 注册路径（假 MCP HTTP server）

    /// 假 server 的 tools/list 顺序：8 个工具，其中 6 个在 `MARKET_SIX` 里，
    /// `get_a_trade_universe` / `get_a_market_snapshot` 不在 → 过滤后剩 6。
    const FAKE_EIGHT: &[&str] = &[
        "get_a_realtime",
        "get_a_hist",
        "get_a_intraday",
        "get_a_indices",
        "get_a_trade_universe",
        "get_a_market_snapshot",
        "get_a_search",
        "get_a_stock_info",
    ];

    /// 假 server 的 8 个工具里我们只暴露这 6 个。
    const MARKET_SIX: &str = r#"{"market":[
    "get_a_realtime","get_a_hist","get_a_intraday",
    "get_a_indices","get_a_search","get_a_stock_info"
]}"#;

    /// 一个最小的 streamable-HTTP MCP server（axum，127.0.0.1:0，**离网**）。
    ///
    /// 行为对齐 astock-data-mcp 的实测形状：`initialize` 回 `Mcp-Session-Id`、
    /// `notifications/initialized` 回 202、`tools/list` 回 `result.tools`、
    /// `tools/call` 回单个 `text` 块。
    mod fake_mcp {
        use std::sync::{Arc, Mutex};

        use axum::Json;
        use axum::Router;
        use axum::extract::State as AxumState;
        use axum::http::{HeaderMap, HeaderValue, StatusCode};
        use axum::response::{IntoResponse, Response};
        use axum::routing::post;
        use serde_json::{Value, json};

        #[derive(Clone)]
        pub struct FakeMcp {
            seen: Arc<Mutex<Vec<String>>>,
            calls: Arc<Mutex<Vec<Value>>>,
            /// `(name, inputSchema)`；schema 决定本地校验能不能拦住坏参数。
            tools: Arc<Vec<(String, Value)>>,
        }

        impl FakeMcp {
            /// 收到的 JSON-RPC 方法序列。
            pub fn methods(&self) -> Vec<String> {
                self.seen.lock().expect("假 server 锁未被毒化").clone()
            }

            /// `tools/call` 的 params 序列。
            pub fn calls(&self) -> Vec<Value> {
                self.calls.lock().expect("假 server 锁未被毒化").clone()
            }
        }

        async fn handler(
            AxumState(fake): AxumState<FakeMcp>,
            _headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let id = body.get("id").cloned().unwrap_or(Value::Null);
            fake.seen
                .lock()
                .expect("假 server 锁未被毒化")
                .push(method.clone());
            match method.as_str() {
                "initialize" => {
                    let mut response = Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "fake-astock", "version": "1.0.0"},
                        },
                    }))
                    .into_response();
                    response
                        .headers_mut()
                        .insert("mcp-session-id", HeaderValue::from_static("fake-session"));
                    response
                }
                "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                "tools/list" => {
                    let tools: Vec<Value> = fake
                    .tools
                    .iter()
                    .map(|(name, schema)| {
                        json!({
                            "name": name,
                            "description": format!("{name} 的说明。第二句不该进 summary 模式。"),
                            "inputSchema": schema,
                        })
                    })
                    .collect();
                    Json(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}}))
                        .into_response()
                }
                "tools/call" => {
                    fake.calls
                        .lock()
                        .expect("假 server 锁未被毒化")
                        .push(body.get("params").cloned().unwrap_or(Value::Null));
                    Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "{\"echo\":\"600519\"}"}],
                            "isError": false,
                        },
                    }))
                    .into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }

        /// 起服务，返回 `(url, 句柄)`。`tools` 的顺序就是 `tools/list` 的顺序。
        pub async fn start(tools: &[&str]) -> (String, FakeMcp) {
            let schemas: Vec<(&str, Value)> = tools
                .iter()
                .map(|name| {
                    (
                        *name,
                        json!({
                            "type": "object",
                            "properties": {"symbol": {"type": "string"}},
                        }),
                    )
                })
                .collect();
            start_with_schemas(&schemas).await
        }

        /// 同 [`start`]，但每个工具带自己的 `inputSchema`（本地校验用例）。
        pub async fn start_with_schemas(tools: &[(&str, Value)]) -> (String, FakeMcp) {
            let fake = FakeMcp {
                seen: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(Mutex::new(Vec::new())),
                tools: Arc::new(
                    tools
                        .iter()
                        .map(|(name, schema)| ((*name).to_owned(), schema.clone()))
                        .collect(),
                ),
            };
            let app = Router::new()
                .route("/mcp", post(handler))
                .with_state(fake.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("绑定假 server");
            let addr = listener.local_addr().expect("本地地址");
            tokio::spawn(async move {
                axum::serve(listener, app).await.expect("假 server 运行");
            });
            (format!("http://{addr}/mcp"), fake)
        }
    }

    fn discovery() -> HttpMcpDiscovery {
        HttpMcpDiscovery::with_timeout(Duration::from_secs(5))
    }

    fn tool_ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    /// 11) 假 MCP server：`tools/list` 8 个 → 过滤后只剩 expose 的 6 个。
    ///
    /// 同时钉住握手形状（initialize → notifications/initialized → tools/list）与
    /// `summary` 的描述压缩。
    #[tokio::test]
    async fn fake_server_filters_eight_tools_to_six() {
        let (url, fake) = fake_mcp::start(FAKE_EIGHT).await;
        let dir = TempDir::new().expect("临时目录");
        let body = format!(
            r#"{{"name":"astock-data","transport":"http","default_url":"{url}","expose":{MARKET_SIX}}}"#
        );
        let preset =
            load_preset_with(&write(&dir, "fake.json", &body), |_| None).expect("合法预设");

        let registration = register_preset(&preset, &discovery())
            .await
            .expect("注册成功")
            .expect("地址已配置 → 有注册结果");
        assert_eq!(
            registration.tools.len(),
            6,
            "8 个工具里只有 6 个在 expose 里：{:?}",
            registration.tool_names()
        );
        assert_eq!(
            registration.filtered_out,
            vec!["get_a_trade_universe", "get_a_market_snapshot"],
            "被过滤掉的要留下名字（诊断：是没暴露还是上游改名）"
        );
        let names = registration.tool_names();
        assert_eq!(names[0], "astock-data__get_a_realtime");
        assert!(names.contains(&"astock-data__get_a_stock_info"));
        assert!(!names.iter().any(|name| name.contains("trade_universe")));

        assert_eq!(
            fake.methods(),
            vec!["initialize", "notifications/initialized", "tools/list"],
            "握手顺序：initialize → initialized → tools/list"
        );
        // summary：只留第一句（`。` 之后不进工具面）。
        assert_eq!(
            registration.tools[0].spec.description,
            "get_a_realtime 的说明…"
        );
        // schema 原样保留（模型要它才能传参）。
        assert_eq!(
            registration.tools[0].spec.parameters["properties"]["symbol"]["type"],
            "string"
        );
    }

    /// 12) `tool_exposure_mode: full` 原样透传描述。
    #[tokio::test]
    async fn full_exposure_mode_keeps_full_description() {
        let (url, _fake) = fake_mcp::start(FAKE_EIGHT).await;
        let dir = TempDir::new().expect("临时目录");
        let body = format!(
            r#"{{"name":"astock-data","transport":"http","default_url":"{url}","expose":{MARKET_SIX}}}"#
        );
        let mut preset =
            load_preset_with(&write(&dir, "full.json", &body), |_| None).expect("合法预设");
        preset.tool_exposure_mode = ToolExposureMode::Full;
        let registration = register_preset(&preset, &discovery())
            .await
            .expect("注册成功")
            .expect("地址已配置");
        assert_eq!(
            registration.tools[0].spec.description,
            "get_a_realtime 的说明。第二句不该进 summary 模式。"
        );
    }

    /// 13) URL 未配置 → 不注册，而且**一次都不拨号**。
    #[derive(Debug, Default)]
    struct CountingDiscovery {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl McpToolDiscovery for CountingDiscovery {
        async fn discover(
            &self,
            _server_url: &str,
            _access_token: &str,
        ) -> Result<Vec<SnapshotToolDraft>, crate::mcp_oauth::McpDiscoveryError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn unconfigured_preset_is_not_registered_and_never_dials() {
        let dir = TempDir::new().expect("临时目录");
        let body = r#"{
      "name": "astock-data",
      "transport": "http",
      "url_env": "ROOSTBOT_ASTOCK_MCP_URL",
      "default_url": "http://127.0.0.1:9/mcp",
      "expose": {"market": ["get_a_realtime"]}
    }"#;
        let preset = load_preset_with(&write(&dir, "off.json", body), |_| None).expect("合法预设");
        assert!(!preset.is_configured());

        let discovery = CountingDiscovery::default();
        assert!(
            register_preset(&preset, &discovery)
                .await
                .expect("未配置不是错误")
                .is_none(),
            "未配置 URL 不能注册"
        );
        let registry = attach_presets(
            ToolRegistry::new(),
            std::slice::from_ref(&preset),
            &discovery,
            false,
            &roostbot_telemetry::Telemetry::disabled(),
        )
        .await;
        assert!(
            registry.surface().specs().is_empty(),
            "未配置 URL → 工具面里不能有预设工具"
        );
        assert_eq!(
            discovery.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "未配置就不该拨号"
        );
    }

    /// 14) 注册进工具面后可以真的调用：`tools/call` 发的是服务端原始工具名。
    #[tokio::test]
    async fn attached_tools_are_callable() {
        let (url, fake) = fake_mcp::start(FAKE_EIGHT).await;
        let dir = TempDir::new().expect("临时目录");
        let body = format!(
            r#"{{"name":"astock-data","transport":"http","default_url":"{url}","expose":{MARKET_SIX}}}"#
        );
        let preset =
            load_preset_with(&write(&dir, "call.json", &body), |_| None).expect("合法预设");

        let registry = attach_presets(
            ToolRegistry::new(),
            &[preset],
            &discovery(),
            true,
            &roostbot_telemetry::Telemetry::disabled(),
        )
        .await;
        let surface = registry.surface();
        let names: Vec<&str> = surface
            .specs()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(names.len(), 6, "{names:?}");

        let tool = registry
            .get("astock-data__get_a_realtime")
            .expect("工具已注册");
        assert!(
            tool.requires_approval(),
            "MCP 工具是不透明外部动作，审批跟着走"
        );
        let output = tool
            .call(&tool_ctx(), serde_json::json!({"symbol": "600519"}))
            .await
            .expect("调用成功");
        assert!(output.content.contains("600519"), "{}", output.content);

        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "一次调用 = 一次 tools/call");
        assert_eq!(
            calls[0]["name"], "get_a_realtime",
            "发服务端原始名，不发折叠名"
        );
        assert_eq!(calls[0]["arguments"]["symbol"], "600519");
    }

    /// 14b) 坏参数在**本地**被拒（`invalid_tool_arguments` + JSON Pointer），
    /// 一次 `tools/call` 都不发；合法参数照常发。
    #[tokio::test]
    async fn bad_arguments_are_rejected_locally_without_upstream_call() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "symbol": {"type": "string", "pattern": "^[0-9]{6}$"},
                "days": {"type": "integer", "minimum": 1, "maximum": 500},
                "mode": {"type": "string", "enum": ["stocks", "indexes"]},
            },
            "required": ["symbol"],
            "additionalProperties": false,
        });
        let (url, fake) = fake_mcp::start_with_schemas(&[("get_a_realtime", schema)]).await;
        let dir = TempDir::new().expect("临时目录");
        let body = format!(
            r#"{{"name":"astock-data","transport":"http","default_url":"{url}","expose":{{"market":["get_a_realtime"]}}}}"#
        );
        let preset =
            load_preset_with(&write(&dir, "bad-args.json", &body), |_| None).expect("合法预设");
        let registry = attach_presets(
            ToolRegistry::new(),
            &[preset],
            &discovery(),
            false,
            &roostbot_telemetry::Telemetry::disabled(),
        )
        .await;
        let tool = registry
            .get("astock-data__get_a_realtime")
            .expect("工具已注册");

        // 必填缺失
        let error = tool
            .call(&tool_ctx(), serde_json::json!({"days": 3}))
            .await
            .expect_err("缺 symbol 必须拒绝");
        match error {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("required"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // pattern 违约：detail 的 JSON Pointer 指到 /symbol
        let error = tool
            .call(&tool_ctx(), serde_json::json!({"symbol": "600519.SH"}))
            .await
            .expect_err("symbol 不符合上游格式");
        match error {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("/symbol"), "{message}");
                assert!(message.contains("pattern"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // minimum 违约
        let error = tool
            .call(
                &tool_ctx(),
                serde_json::json!({"symbol": "600519", "days": 0}),
            )
            .await
            .expect_err("days 越界");
        match error {
            ToolError::Coded { message, .. } => {
                assert!(message.contains("/days"), "{message}");
                assert!(message.contains("minimum"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // additionalProperties 违约
        let error = tool
            .call(
                &tool_ctx(),
                serde_json::json!({"symbol": "600519", "surprise": true}),
            )
            .await
            .expect_err("多余字段");
        match error {
            ToolError::Coded { message, .. } => {
                assert!(message.contains("additionalProperties"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }

        // 本地拒绝 = 上游只看到握手，没看到 tools/call。
        assert!(
            !fake.methods().iter().any(|method| method == "tools/call"),
            "本地拒绝后不该发 tools/call: {:?}",
            fake.methods()
        );
        assert!(fake.calls().is_empty());

        // 合法参数照常发；证明校验没有误伤。
        tool.call(
            &tool_ctx(),
            serde_json::json!({"symbol": "600519", "days": 30}),
        )
        .await
        .expect("合法参数必须通过");
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(fake.calls()[0]["arguments"]["symbol"], "600519");
    }

    /// 15) 真资产 + 假 server 的 47 个工具：过滤后正好是 expose 的 8 个。
    #[tokio::test]
    async fn repo_asset_registers_eight_of_forty_seven() {
        let (url, _fake) = fake_mcp::start(ALL_TOOLS).await;
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/mcp/astock-data.json");
        let preset = load_preset_with(&path, |name| {
            (name == "ROOSTBOT_ASTOCK_MCP_URL").then(|| url.clone())
        })
        .expect("assets/mcp/astock-data.json 必须合法");
        assert!(preset.is_configured(), "url_env 给了值 → 已配置");

        let registration = register_preset(&preset, &discovery())
            .await
            .expect("注册成功")
            .expect("已配置");
        assert_eq!(
            registration.tools.len(),
            8,
            "{:?}",
            registration.tool_names()
        );
        assert_eq!(registration.filtered_out.len(), 47 - 8);
        let names = registration.tool_names();
        assert!(names.contains(&"astock-data__get_a_financials"));
        assert!(names.contains(&"astock-data__get_a_financial_statements"));
        assert!(
            !names
                .iter()
                .any(|name| name.contains("get_a_limit_up_pool"))
        );
    }

    /// 16) disabled 预设：解析成功、带 disabled_reason，但**不注册、不拨号**。
    #[tokio::test]
    async fn disabled_preset_is_listed_but_not_registered() {
        let dir = TempDir::new().expect("临时目录");
        let body = r#"{
          "name": "pack-yfinance",
          "description": "yfinance 四个 stdio server",
          "enabled": false,
          "requires": ["uv", "python 3.11+", "yfinance"],
          "reason": "本仓没有 yfinance 依赖",
          "transport": "http",
          "default_url": "http://127.0.0.1:9/mcp",
          "expose": {"market": ["a"]}
        }"#;
        let preset = load_preset_with(&write(&dir, "disabled.json", body), |_| None)
            .expect("disabled 预设本身合法");
        assert!(!preset.enabled);
        assert_eq!(preset.requires, vec!["uv", "python 3.11+", "yfinance"]);
        assert_eq!(
            preset.disabled_reason().as_deref(),
            Some("本仓没有 yfinance 依赖")
        );

        let discovery = CountingDiscovery::default();
        assert!(
            register_preset(&preset, &discovery)
                .await
                .expect("disabled 不是错误")
                .is_none(),
            "disabled 预设不能注册"
        );
        let registry = attach_presets(
            ToolRegistry::new(),
            std::slice::from_ref(&preset),
            &discovery,
            false,
            &roostbot_telemetry::Telemetry::disabled(),
        )
        .await;
        assert!(registry.surface().specs().is_empty());
        assert_eq!(
            discovery.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "disabled 不该拨号"
        );
    }

    #[test]
    fn wildcard_expose_means_every_discovered_tool() {
        let preset = McpPreset {
            name: "quant-mcp__news".to_owned(),
            description: None,
            enabled: true,
            requires: Vec::new(),
            reason: None,
            transport: McpTransport::Http,
            url: Some("http://127.0.0.1:50059/mcp".to_owned()),
            url_env: None,
            default_url: None,
            expose: BTreeMap::from([("all".to_owned(), vec!["*".to_owned()])]),
            tool_exposure_mode: ToolExposureMode::Summary,
        };
        assert!(preset.is_exposed("anything"));
        assert_eq!(preset.exposed_count(), 1);
    }

    /// 17) `enabled: false` 必须写 `reason`：禁用了不解释 = 配置错。
    #[test]
    fn disabled_preset_without_reason_is_rejected() {
        let dir = TempDir::new().expect("临时目录");
        let body = r#"{
          "name": "x",
          "enabled": false,
          "transport": "http",
          "default_url": "http://127.0.0.1:9/mcp",
          "expose": {"market": ["a"]}
        }"#;
        let err = load_preset_with(&write(&dir, "no-reason.json", body), |_| None)
            .expect_err("disabled 缺 reason 必须报错");
        assert!(
            matches!(err, PresetError::DisabledWithoutReason { .. }),
            "{err}"
        );
    }

    /// 18) 包清单：5 个带 mcp.json 的包，默认全 disabled，各带 reason/requires/server。
    ///
    /// 列表视图只回 env 的 key 名，不回 value。
    #[test]
    fn bundled_pack_manifests_are_disabled_and_complete() {
        let packs = bundled_packs().expect("assets/mcp/<pack>.json 必须合法");
        assert_eq!(packs.len(), 6, "只有 6 个包带 mcp.json");
        assert_eq!(
            packs
                .iter()
                .map(|pack| pack.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "a-share",
                "alternative-data",
                "langalpha-market-data",
                "sec-filings",
                "yfinance",
                "quant-mcp",
            ]
        );
        for pack in packs {
            assert!(!pack.requires.is_empty(), "{} 缺 requires", pack.name);
            assert!(!pack.servers.is_empty(), "{} 缺 servers", pack.name);
            if pack.name == "quant-mcp" {
                // The umbrella pack is enabled: its HTTP members register when
                // their URL is configured, while stdio members still wait for
                // the sandbox sidecar. It is intentionally mixed, not disabled.
                assert!(pack.enabled, "quant-mcp 是 HTTP/stdio 混合伞包");
                let view = pack_view(pack);
                assert_eq!(view.transport, "mixed");
                for (server, spec) in &pack.servers {
                    match spec.transport.as_str() {
                        "http" | "sse" => assert!(
                            spec.url_env.is_some() || spec.default_url.is_some(),
                            "HTTP server {server} 缺地址来源"
                        ),
                        "stdio" => assert!(
                            spec.command
                                .as_deref()
                                .is_some_and(|command| !command.is_empty()),
                            "stdio server {server} 缺 command"
                        ),
                        other => panic!("未知 transport {other}"),
                    }
                }
                continue;
            }
            assert!(!pack.enabled, "{} 默认必须 disabled", pack.name);
            assert!(
                pack.reason
                    .as_deref()
                    .is_some_and(|reason| !reason.is_empty()),
                "{} 缺 reason",
                pack.name
            );
            for (server, spec) in &pack.servers {
                assert_eq!(spec.transport, "stdio", "{} 的 {server}", pack.name);
                assert!(
                    spec.command
                        .as_deref()
                        .is_some_and(|command| !command.is_empty()),
                    "{} 的 {server} 缺 command",
                    pack.name
                );
            }

            let view = pack_view(pack);
            assert_eq!(view.transport, "stdio");
            assert!(view.disabled_reason.is_some());
            assert_eq!(view.servers.len(), pack.servers.len());
            for server in &view.servers {
                assert!(
                    !server.env_keys.iter().any(|key| key.contains('=')),
                    "env_keys 只能是名字: {server:?}"
                );
            }
        }
    }

    /// 20) yfinance P0：4 个 connector 共用**一个** pinned uvx 进程，各自 expose
    ///     一组工具；合起来覆盖 server 的 18 个工具。
    #[test]
    fn yfinance_pack_is_one_pinned_process_split_into_four_connectors() {
        let pack = bundled_pack("yfinance").expect("yfinance 必须在 5 个包里");
        assert!(!pack.enabled, "默认仍由 sidecar env 开关启用");
        assert_eq!(pack.exposure_mode(), ToolExposureMode::Summary);
        assert_eq!(pack.startup_timeout_secs, Some(60));
        assert_eq!(
            pack.startup_timeout(Duration::from_secs(5)),
            Duration::from_secs(60),
            "首次 initialize 用包级上限"
        );
        assert_eq!(pack.servers.len(), 4, "plugin.json 声明了 4 个 connector");

        let mut exposed = std::collections::BTreeSet::new();
        for (server, spec) in &pack.servers {
            assert_eq!(spec.process.as_deref(), Some("yfmcp"), "{server}");
            assert_eq!(spec.command.as_deref(), Some("uvx"), "{server}");
            assert!(
                spec.args.iter().any(|arg| arg == "yfinance-mcp==0.1.2"),
                "{server} 必须钉 server 包版本"
            );
            assert!(
                spec.args.iter().any(|arg| arg == "mcp<2"),
                "{server} 必须钉 mcp<2（mcp 2.x 没有 FastMCP）"
            );
            assert!(!spec.expose.is_empty(), "{server} 必须声明 expose");
            for tool in &spec.expose {
                assert!(
                    exposed.insert(tool.as_str()),
                    "工具 {tool} 被 expose 了两遍"
                );
            }
        }
        assert_eq!(exposed.len(), 18, "unpacked server 有 18 个工具");
    }

    fn pack_server(command: &str, process: Option<&str>) -> PackServer {
        PackServer {
            transport: "stdio".to_owned(),
            command: Some(command.to_owned()),
            args: vec!["server".to_owned()],
            env: BTreeMap::new(),
            url: None,
            url_env: None,
            default_url: None,
            process: process.map(str::to_owned),
            expose: Vec::new(),
        }
    }

    fn pack_with(servers: BTreeMap<String, PackServer>) -> McpPackPreset {
        McpPackPreset {
            name: "p".to_owned(),
            description: None,
            enabled: false,
            requires: Vec::new(),
            reason: Some("test".to_owned()),
            tool_exposure_mode: None,
            startup_timeout_secs: None,
            servers,
        }
    }

    /// 21) 未知 exposure 拼写是配置错，不静默回退。
    #[test]
    fn pack_validation_rejects_unknown_exposure_mode() {
        let mut pack = pack_with(BTreeMap::from([(
            "a".to_owned(),
            pack_server("python3", None),
        )]));
        pack.tool_exposure_mode = Some("compact".to_owned());
        assert!(validate_pack(pack).is_ok(), "compact 是 summary 的别名");

        let mut pack = pack_with(BTreeMap::from([(
            "a".to_owned(),
            pack_server("python3", None),
        )]));
        pack.tool_exposure_mode = Some("summary".to_owned());
        assert!(validate_pack(pack).is_ok());

        let mut pack = pack_with(BTreeMap::from([(
            "a".to_owned(),
            pack_server("python3", None),
        )]));
        pack.tool_exposure_mode = Some("nope".to_owned());
        assert!(matches!(
            validate_pack(pack),
            Err(PresetError::UnknownExposureMode { .. })
        ));
    }

    /// 22) 同一个 process 下的条目必须真的能共用同一个进程。
    #[test]
    fn pack_validation_rejects_shared_process_with_different_command() {
        let servers = BTreeMap::from([
            ("a".to_owned(), pack_server("python3", Some("shared"))),
            ("b".to_owned(), pack_server("uvx", Some("shared"))),
        ]);
        let err = validate_pack(pack_with(servers)).expect_err("command 不一致必须报错");
        assert!(
            matches!(err, PresetError::InvalidPackServer { .. }),
            "{err}"
        );

        let servers = BTreeMap::from([
            ("a".to_owned(), pack_server("python3", Some("shared"))),
            ("b".to_owned(), pack_server("python3", Some("shared"))),
        ]);
        assert!(validate_pack(pack_with(servers)).is_ok());
    }

    /// 23) 包清单不是单 server 预设：加载 `assets/mcp` 时只得到 astock-data。
    #[test]
    fn pack_manifests_are_not_single_server_presets() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/mcp");
        let (presets, errors) = load_presets(&dir);
        assert!(errors.is_empty(), "{errors:?}");
        let names: Vec<&str> = presets.iter().map(|preset| preset.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["astock-data"],
            "包清单没有顶层 transport，应被 load_presets 跳过"
        );
    }
}

#[cfg(test)]
mod preset_dir_tests {
    use std::path::PathBuf;

    use super::load_presets;

    fn write(dir: &std::path::Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).expect("写文件");
    }

    /// 目录里混着非预设 JSON（一致性向量）时，只加载真正的预设。
    #[test]
    fn non_preset_json_is_skipped_not_an_error() {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("rb-presets-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("建目录");
        write(
            &dir,
            "fold_vectors.json",
            r#"{"description":"x","vectors":[]}"#,
        );
        write(
            &dir,
            "demo.json",
            r#"{"name":"demo","transport":"http","default_url":"http://127.0.0.1:9/mcp",
                "expose":{"market":["a"]},"tool_exposure_mode":"summary"}"#,
        );
        let (presets, errors) = load_presets(&dir);
        assert_eq!(presets.len(), 1, "只应加载 demo");
        assert!(errors.is_empty(), "非预设文件不应报错: {errors:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 有 transport 但坏掉的预设仍然报错（配置错误不能被静默吞掉）。
    #[test]
    fn broken_preset_with_transport_still_errors() {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("rb-presets-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("建目录");
        write(&dir, "bad.mcp.json", r#"{"transport":"http"}"#);
        let (presets, errors) = load_presets(&dir);
        assert!(presets.is_empty());
        assert_eq!(errors.len(), 1, "{errors:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

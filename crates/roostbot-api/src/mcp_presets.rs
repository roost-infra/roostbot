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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use roostbot_store::McpTransport;
use serde::{Deserialize, Serialize};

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
pub const SUMMARY_DESCRIPTION_CHARS: usize = 160;

impl ToolExposureMode {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "summary" => Some(Self::Summary),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// 这个模式下这条描述该长什么样。
    #[must_use]
    pub fn describe(self, description: &str) -> String {
        match self {
            Self::Full => description.to_owned(),
            Self::Summary => summarize_description(description),
        }
    }
}

/// 首个句子（句号/换行处截断）+ 字符上限。
fn summarize_description(description: &str) -> String {
    let text = description.trim();
    if text.is_empty() {
        return String::new();
    }
    let first = text
        .split(['。', '\n'])
        .map(str::trim)
        .find(|part| !part.is_empty())
        .unwrap_or(text);
    let mut out: String = first.chars().take(SUMMARY_DESCRIPTION_CHARS).collect();
    if out.chars().count() < first.chars().count() {
        out.push('…');
    }
    out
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
    #[error("preset {name} 的 tool_exposure_mode 未知: {mode}（只支持 summary / full）")]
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

    /// 某工具是否在 `expose` 里（跨域查）。
    #[must_use]
    pub fn is_exposed(&self, tool: &str) -> bool {
        self.expose
            .values()
            .any(|tools| tools.iter().any(|name| name == tool))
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
        match load_preset_with(&path, lookup) {
            Ok(preset) => presets.push(preset),
            Err(err) => errors.push(err),
        }
    }
    (presets, errors)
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
        write(&dir, "bad.json", r#"{"name":"x"}"#);
        write(&dir, "notes.txt", "不是预设");
        let (presets, errors) = load_presets_with(dir.path(), |_| None);
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].name, "astock-data");
        assert_eq!(errors.len(), 1);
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
}

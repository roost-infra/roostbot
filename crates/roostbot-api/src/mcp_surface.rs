//! MCP 用户级 / 内置面的**部署配置**（不是存储）。
//!
//! 两类东西都属于"这个部署有什么"，而不是"某个用户存了什么"：
//!
//! - [`BuiltinMcpCatalog`]：内置服务清单，来自与 `models.json` 同级的静态文件
//!   `builtin_mcp.json`（可用 `ROOSTBOT_BUILTIN_MCP_PATH` 覆盖）。文件不存在 =
//!   这个部署没有内置服务，接口返回**空列表 200**，不是错误。每用户是否启用存在
//!   `mcp_builtin_enabled`（[`roostbot_store::UserMcpStore`]）。
//! - [`McpOAuthConfig`]：MCP OAuth 的最小部署配置（授权地址 / client_id / 回调）。
//!   三项缺一 = 没有配置 OAuth，`oauth/start` 回 **503 `mcp_oauth_unconfigured`**。
//!
//! 为什么不做成 `Stores` 的字段：它们不是领域事实，没有"按用户/工作区持久化"
//! 的语义；照 [`crate::catalog::ModelCatalog`] 的先例，作为 `AppState` 的只读清单。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use roostbot_store::McpTransport;

/// 覆盖内置清单路径的环境变量。
pub const BUILTIN_MCP_PATH_ENV: &str = "ROOSTBOT_BUILTIN_MCP_PATH";

/// 内置于 `models.json` 同级的默认文件名。
pub const DEFAULT_BUILTIN_MCP_FILE: &str = "builtin_mcp.json";

/// OAuth 授权端点环境变量。
pub const MCP_OAUTH_AUTHORIZE_URL_ENV: &str = "ROOSTBOT_MCP_OAUTH_AUTHORIZE_URL";
/// OAuth `client_id` 环境变量。
pub const MCP_OAUTH_CLIENT_ID_ENV: &str = "ROOSTBOT_MCP_OAUTH_CLIENT_ID";
/// OAuth 回调地址环境变量。
pub const MCP_OAUTH_REDIRECT_URI_ENV: &str = "ROOSTBOT_MCP_OAUTH_REDIRECT_URI";
/// 可选的 `scope`。
pub const MCP_OAUTH_SCOPE_ENV: &str = "ROOSTBOT_MCP_OAUTH_SCOPE";
/// 可选的 token 端点（授权码换 token 用）。上传的自定义客户端配置优先。
pub const MCP_OAUTH_TOKEN_URL_ENV: &str = "ROOSTBOT_MCP_OAUTH_TOKEN_URL";
/// 可选的部署级 `client_secret`（机密客户端；只在内存里用，不进响应/日志）。
pub const MCP_OAUTH_CLIENT_SECRET_ENV: &str = "ROOSTBOT_MCP_OAUTH_CLIENT_SECRET";

/// 待授权 `state` 的有效期（秒）。回包原样告诉前端，避免它猜。
pub const MCP_OAUTH_STATE_TTL_SECONDS: u64 = 600;

/// 一条内置 MCP server 声明的 vault 凭据元数据。
///
/// 与 dsalpa 的 `VaultBlueprint` 同形：**纯元数据，不碰值**。用于
/// `GET /api/v1/mcp/vault/blueprints` 的 "recommended but not set" 列表，
/// 让用户不必翻文档就知道某个集成需要哪个 secret 名。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultBlueprint {
    /// 就是 vault 里的 secret 名（同一个名字的多个声明是别名，`used_by` 合并）。
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub docs_url: Option<String>,
    /// 前端对**值**做校验的提示（后端永不拿它跑明文）。
    #[serde(default)]
    pub regex: Option<String>,
}

/// 一条内置 MCP server 的静态声明。**不含密钥**。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuiltinMcpServer {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub transport: McpTransport,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
    /// 进程级开关：`false` 表示这个部署不启用它（同名条目仍可存在）。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 这个 server 期望用户在 vault 里配的凭据（**只有元数据**）。
    #[serde(default)]
    pub vault_blueprints: Vec<VaultBlueprint>,
}

const fn default_enabled() -> bool {
    true
}

impl BuiltinMcpServer {
    /// 浏览器内置项：`name="browser"`、streamable HTTP、端点是部署配置。
    ///
    /// 这是 [`BuiltinMcpServer`] 目前**唯一**在代码里（而非 `builtin_mcp.json`）
    /// 构造的条目：它跟着 `ROOSTBOT_BROWSER_MCP_URL` 走，不是一个静态清单。
    /// 是否有资格接进线程的工具面由 [`crate::browser::browser_mcp_entry`] 判定
    /// （端点 + 能力开关缺一不可）；这里只负责形状。
    #[must_use]
    pub fn browser(config: &crate::browser_mcp::BrowserMcpConfig) -> Self {
        Self {
            name: crate::browser::BROWSER_MCP_SERVER_NAME.to_owned(),
            description: "Sandboxed Chromium driven by Playwright MCP (built-in when ROOSTBOT_BROWSER_MCP_URL is set)."
                .to_owned(),
            transport: McpTransport::Http,
            command: None,
            args: Vec::new(),
            url: Some(config.endpoint().to_owned()),
            enabled: true,
            // 浏览器端点只绑回环、不带凭据：没有要用户在 vault 里配的东西。
            vault_blueprints: Vec::new(),
        }
    }
}

/// `builtin_mcp.json` 的根对象。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BuiltinMcpCatalog {
    #[serde(default)]
    servers: Vec<BuiltinMcpServer>,
}

impl BuiltinMcpCatalog {
    /// 从 JSON 文本解析并校验（重复名 / 非法名 / transport 形状）。
    pub fn from_json(raw: &str) -> Result<Self, String> {
        let catalog: Self = serde_json::from_str(raw)
            .map_err(|err| format!("builtin_mcp 清单不是合法 JSON: {err}"))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// 读文件。**文件不存在 = 空清单**（不是错误）。
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::from_json(&raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("读取 {} 失败: {err}", path.display())),
        }
    }

    /// 按环境变量解析路径并加载。坏清单只记日志、退化为空——内置目录坏了不该
    /// 让整个服务起不来（与模型清单的回退策略一致）。
    #[must_use]
    pub fn from_env() -> Self {
        let path = builtin_mcp_path();
        match Self::load(&path) {
            Ok(catalog) => catalog,
            Err(err) => {
                tracing::error!(
                    path = %path.display(),
                    error = %err,
                    "内置 MCP 清单加载失败；按空清单处理"
                );
                Self::default()
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::with_capacity(self.servers.len());
        for server in &self.servers {
            if !valid_server_name(&server.name) {
                return Err(format!("内置 MCP 名字非法: {}", server.name));
            }
            if !seen.insert(server.name.as_str()) {
                return Err(format!("内置 MCP 名字重复: {}", server.name));
            }
            match server.transport {
                McpTransport::Stdio
                    if server
                        .command
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty) =>
                {
                    return Err(format!("内置 MCP {} 是 stdio，但缺 command", server.name));
                }
                McpTransport::Sse | McpTransport::Http
                    if server
                        .url
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty) =>
                {
                    return Err(format!("内置 MCP {} 是远程传输，但缺 url", server.name));
                }
                _ => {}
            }
            for blueprint in &server.vault_blueprints {
                if !valid_vault_blueprint_name(&blueprint.name) {
                    return Err(format!(
                        "内置 MCP {} 的 vault blueprint 名字非法: {}",
                        server.name, blueprint.name
                    ));
                }
            }
        }
        Ok(())
    }

    /// 进程级启用的内置服务（`enabled: false` 的条目被静态关闭）。
    #[must_use]
    pub fn servers(&self) -> Vec<&BuiltinMcpServer> {
        self.servers
            .iter()
            .filter(|server| server.enabled)
            .collect()
    }

    /// 按名字取（含静态关闭的条目：返回 404 前要先判断"清单里有没有"）。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&BuiltinMcpServer> {
        self.servers.iter().find(|server| server.name == name)
    }

    /// 清单里是否有这个名字（含静态关闭）。
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

/// 清单路径：`ROOSTBOT_BUILTIN_MCP_PATH` 优先，否则 `models.json` 的同级目录。
#[must_use]
/// vault secret 名：与 roostbot-api 的 `SECRET_NAME_PATTERN` 同一规则。
fn valid_vault_blueprint_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

pub fn builtin_mcp_path() -> PathBuf {
    if let Ok(raw) = std::env::var(BUILTIN_MCP_PATH_ENV)
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw);
    }
    let models = std::env::var(crate::catalog::MODELS_PATH_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map_or_else(
            || PathBuf::from(crate::catalog::DEFAULT_MODELS_FILE),
            PathBuf::from,
        );
    models
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(DEFAULT_BUILTIN_MCP_FILE)
}

/// server 名规则（与工作区级同一套）：小写字母/数字开头，只含 `a-z0-9_-`，≤64。
#[must_use]
pub fn valid_server_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

/// MCP OAuth 的最小部署配置。
///
/// 部署级的客户端配置：授权端点 / client_id / 回调地址，外加**可选**的 token
/// 端点与 client_secret（用来完成授权码交换）。用户上传的自定义客户端配置
/// （`mcp_servers.provider_config.oauth`）优先于这里。
#[derive(Clone)]
pub struct McpOAuthConfig {
    pub authorize_url: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scope: Option<String>,
    /// 授权码换 token 的端点。没有它就只能拼授权 URL，回调无法完成
    /// （上传的自定义客户端配置自带 token 端点，不依赖这里）。
    pub token_url: Option<String>,
    /// 机密客户端的 `client_secret`。**只在内存里**用于 token 请求；
    /// `Debug` 手写，绝不打印。
    pub client_secret: Option<String>,
}

impl std::fmt::Debug for McpOAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuthConfig")
            .field("authorize_url", &self.authorize_url)
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field("scope", &self.scope)
            .field("token_url", &self.token_url)
            .field(
                "client_secret",
                &self
                    .client_secret
                    .as_ref()
                    .map_or("<absent>", |_| "<redacted>"),
            )
            .finish()
    }
}

impl McpOAuthConfig {
    #[must_use]
    pub fn new(
        authorize_url: impl Into<String>,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
        scope: Option<String>,
    ) -> Self {
        Self {
            authorize_url: authorize_url.into(),
            client_id: client_id.into(),
            redirect_uri: redirect_uri.into(),
            scope: scope.filter(|value| !value.trim().is_empty()),
            token_url: None,
            client_secret: None,
        }
    }

    /// 补上 token 端点（部署级授权码换 token）。
    #[must_use]
    pub fn with_token_url(mut self, token_url: impl Into<String>) -> Self {
        self.token_url = Some(token_url.into());
        self
    }

    /// 补上部署级 `client_secret`（机密客户端）。
    #[must_use]
    pub fn with_client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = Some(client_secret.into());
        self
    }

    /// 三项必需配置齐全才返回 `Some`。
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let required = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let mut config = Self::new(
            required(MCP_OAUTH_AUTHORIZE_URL_ENV)?,
            required(MCP_OAUTH_CLIENT_ID_ENV)?,
            required(MCP_OAUTH_REDIRECT_URI_ENV)?,
            required(MCP_OAUTH_SCOPE_ENV),
        );
        if let Some(token_url) = required(MCP_OAUTH_TOKEN_URL_ENV) {
            config = config.with_token_url(token_url);
        }
        if let Some(client_secret) = required(MCP_OAUTH_CLIENT_SECRET_ENV) {
            config = config.with_client_secret(client_secret);
        }
        Some(config)
    }

    /// 拼部署级授权 URL（不含 PKCE；回调路径用 `mcp_oauth::build_authorize_url`）。
    #[must_use]
    pub fn authorize_url(&self, state: &str) -> String {
        let mut url = self.authorize_url.clone();
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("response_type=code");
        url.push_str("&client_id=");
        url.push_str(&percent_encode(&self.client_id));
        url.push_str("&redirect_uri=");
        url.push_str(&percent_encode(&self.redirect_uri));
        url.push_str("&state=");
        url.push_str(&percent_encode(state));
        if let Some(scope) = &self.scope {
            url.push_str("&scope=");
            url.push_str(&percent_encode(scope));
        }
        url
    }
}

/// RFC 3986 unreserved 之外一律百分号编码（query 参数用）。
pub(crate) fn percent_encode(raw: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            // 写入 `String` 不会失败；`write!` 避免 `format!` 的额外分配。
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
  "servers": [
    {"name": "github", "description": "GitHub", "transport": "stdio",
     "command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"]},
    {"name": "browser", "description": "", "transport": "http",
     "url": "https://example.com/mcp", "enabled": false}
  ]
}"#;

    #[test]
    fn catalog_parses_and_honours_process_switch() {
        let catalog = BuiltinMcpCatalog::from_json(SAMPLE).expect("清单合法");
        assert_eq!(catalog.servers().len(), 1);
        assert_eq!(catalog.servers()[0].name, "github");
        // 静态关闭的条目仍能按名字找到（用于"存在但被部署关掉"的语义）。
        assert!(catalog.contains("browser"));
        assert!(!catalog.get("browser").expect("存在").enabled);
    }

    #[test]
    fn catalog_rejects_bad_entries() {
        let duplicate = r#"{"servers":[
          {"name":"one","transport":"stdio","command":"npx"},
          {"name":"one","transport":"stdio","command":"npx"}]}"#;
        assert!(BuiltinMcpCatalog::from_json(duplicate).is_err());

        let bad_name = r#"{"servers":[{"name":"Bad Name","transport":"stdio","command":"npx"}]}"#;
        assert!(BuiltinMcpCatalog::from_json(bad_name).is_err());

        let bad_shape = r#"{"servers":[{"name":"remote","transport":"http"}]}"#;
        assert!(BuiltinMcpCatalog::from_json(bad_shape).is_err());
    }

    #[test]
    fn missing_file_is_empty_not_error() {
        let path = std::env::temp_dir().join("roostbot-no-such-builtin-mcp.json");
        let _ = std::fs::remove_file(&path);
        assert!(BuiltinMcpCatalog::load(&path).unwrap().servers().is_empty());
    }

    #[test]
    fn oauth_url_carries_encoded_parameters() {
        let config = McpOAuthConfig::new(
            "https://auth.example.com/authorize",
            "client id",
            "https://app.example.com/cb?x=1",
            Some("mcp.read".to_owned()),
        );
        let url = config.authorize_url("state-1");
        assert!(url.starts_with("https://auth.example.com/authorize?response_type=code"));
        assert!(url.contains("client_id=client%20id"));
        assert!(url.contains("redirect_uri=https%3A%2F%2Fapp.example.com%2Fcb%3Fx%3D1"));
        assert!(url.contains("state=state-1"));
        assert!(url.contains("scope=mcp.read"));
    }
}

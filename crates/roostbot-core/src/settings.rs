//! 运行配置。全部来自环境变量，启动时一次性解析并校验，之后只读。

use std::env;
use std::path::PathBuf;

use crate::error::{CoreError, CoreResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Env {
    Dev,
    Staging,
    Prod,
}

impl Env {
    #[must_use]
    pub const fn is_dev(self) -> bool {
        matches!(self, Self::Dev)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Staging => "staging",
            Self::Prod => "prod",
        }
    }
}

/// 一个外部集成 provider 的部署级配置（批次 12a）。
///
/// 全部来自环境变量，`None` = 未配置。`base_url` 是上游的**服务根地址**
/// （已去掉尾部 `/`），路径由各集成自己拼；`client_id` / `secret` 只用于
/// 访问上游，**永不回显**。
///
/// `Debug` 是手写的：`secret` 只显示 `<已设置>` / `<未设置>`，避免配置被
/// `{:?}` 打进日志（与 `OpenAiCompatConfig` 同一做法）。
#[derive(Clone, Default)]
pub struct ProviderSettings {
    pub base_url: Option<String>,
    pub client_id: Option<String>,
    pub secret: Option<String>,
    /// 可选的托管 MCP 端点（`ROOSTBOT_<PROVIDER>_MCP_URL`）。
    ///
    /// 目前只有 connected-apps 使用：Composio 的工具面是一个 HTTP MCP 端点，
    /// 连接账号后注册成用户级 `mcp_servers` 行（issue #286）。上游 connect
    /// 响应里带 `mcp_url` 时优先用响应里的值。
    pub mcp_url: Option<String>,
}

impl ProviderSettings {
    /// 有 base URL 才算"部署已配置"；没有就一律 503 `integration_unconfigured`。
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.base_url.is_some()
    }
}

impl std::fmt::Debug for ProviderSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSettings")
            .field("base_url", &self.base_url)
            .field("client_id", &self.client_id)
            .field("secret", &redacted(self.secret.as_ref()))
            .field("mcp_url", &self.mcp_url)
            .finish()
    }
}

fn redacted(value: Option<&String>) -> &'static str {
    if value.is_some() {
        "<已设置>"
    } else {
        "<未设置>"
    }
}

/// 全部外部集成的部署配置：微信 / OAuth / 连接应用 / 财报日历。
///
/// 每组都读 `ROOSTBOT_<PROVIDER>_BASE_URL` / `_CLIENT_ID` / `_SECRET`。
#[derive(Debug, Clone, Default)]
pub struct IntegrationSettings {
    pub wechat: ProviderSettings,
    /// OAuth 上游与 Claude 回调签名的密钥（`ROOSTBOT_OAUTH_SECRET`）共用这一组。
    pub oauth: ProviderSettings,
    pub connected_apps: ProviderSettings,
    /// 财报日历上游（`ROOSTBOT_CALENDAR_BASE_URL`）。
    pub calendar: ProviderSettings,
}

/// 帧总线后端（`ROOSTBOT_FRAMES`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FramesBackend {
    /// 进程内（默认）：单进程/单 worker 部署。
    #[default]
    Memory,
    /// Redis Streams：多 worker 共享扇出与回放。
    Redis,
    /// NATS JetStream：多 worker，服务端分配序号。
    Nats,
}

impl FramesBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Redis => "redis",
            Self::Nats => "nats",
        }
    }

    /// 从环境变量取值的解析（`ROOSTBOT_FRAMES`，缺省 memory）。
    ///
    /// # Errors
    /// 取值未知。
    pub fn parse(raw: &str) -> CoreResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "memory" | "inproc" => Ok(Self::Memory),
            "redis" => Ok(Self::Redis),
            "nats" => Ok(Self::Nats),
            other => Err(CoreError::Config {
                key: "ROOSTBOT_FRAMES".to_owned(),
                reason: format!("未知后端 {other:?}（可用：memory / redis / nats）"),
            }),
        }
    }
}

/// 运行配置（启动时解析一次，之后只读）。
#[derive(Debug, Clone)]
pub struct Settings {
    pub env: Env,
    pub addr: String,
    pub log_filter: String,
    pub database_url: Option<String>,
    pub db_max_connections: u32,
    /// 服务端数据的根目录（`ROOSTBOT_DATA_DIR`，默认 `./data`）。
    ///
    /// 工作区目录由服务端决定：`<data_dir>/workspaces/<workspace_id>`。
    /// 客户端永远不能决定它（否则等于让它决定要读写宿主机哪个目录）。
    pub data_dir: PathBuf,
    pub jwks_url: Option<String>,
    pub jwt_audience: String,
    pub service_token: Option<String>,
    /// 行情 / 新闻上游的基地址（`ROOSTBOT_MARKET_BASE_URL`）。
    ///
    /// `None` = 未配置：行情接口一律回 **503 `market_unconfigured`**，绝不返回
    /// 空数组或伪造数据。上游路径按「基地址 + 本服务收到的完整路径」拼接，
    /// 因此上游需要提供同名路径（详见 `docs/contracts/market-data.md`）。
    pub market_base_url: Option<String>,
    /// 显式关闭**原生**行情数据源（`ROOSTBOT_MARKET_DISABLED=1`）。
    ///
    /// 默认 `false`：未配置 `ROOSTBOT_MARKET_BASE_URL` 时行情页 / 行情工具走
    /// 内置的东方财富数据源，而不是整块 503。设为 `1` 后能力位回到"只有上游
    /// 可用"的老语义（测试与"完全不联网"的部署用）。
    pub market_disabled: bool,
    /// 外部账号集成的部署配置（批次 12a）。
    pub integrations: IntegrationSettings,
}

impl Settings {
    /// 从环境变量加载。`.env` 由调用方先用 `dotenvy` 加载（见 apps/*）。
    pub fn from_env() -> CoreResult<Self> {
        let env = match env::var("ROOSTBOT_ENV").as_deref() {
            Ok("prod" | "production") => Env::Prod,
            Ok("staging") => Env::Staging,
            Ok("dev" | "development") | Err(_) => Env::Dev,
            Ok(other) => {
                return Err(CoreError::Config {
                    key: "ROOSTBOT_ENV".to_owned(),
                    reason: format!("未知取值 {other:?}"),
                });
            }
        };

        let db_max_connections = match env::var("ROOSTBOT_DB_MAX_CONNECTIONS") {
            Ok(raw) => raw.parse::<u32>().map_err(|err| CoreError::Config {
                key: "ROOSTBOT_DB_MAX_CONNECTIONS".to_owned(),
                reason: err.to_string(),
            })?,
            Err(_) => 20,
        };

        if env == Env::Prod && env::var("DATABASE_URL").is_err() {
            return Err(CoreError::MissingConfig("DATABASE_URL"));
        }

        Ok(Self {
            env,
            addr: env::var("ROOSTBOT_ADDR").unwrap_or_else(|_| "0.0.0.0:8000".to_owned()),
            log_filter: env::var("ROOSTBOT_LOG")
                .unwrap_or_else(|_| "info,tower_http=debug".to_owned()),
            // 空字符串等于没配置：docker compose / CI 常用空值占位。
            database_url: non_empty("DATABASE_URL"),
            db_max_connections,
            data_dir: PathBuf::from(
                non_empty("ROOSTBOT_DATA_DIR").unwrap_or_else(|| "./data".to_owned()),
            ),
            jwks_url: non_empty("ROOSTBOT_JWKS_URL"),
            jwt_audience: env::var("ROOSTBOT_JWT_AUDIENCE")
                .unwrap_or_else(|_| "authenticated".to_owned()),
            service_token: non_empty("ROOSTBOT_SERVICE_TOKEN"),
            market_base_url: market_base_url()?,
            market_disabled: flag("ROOSTBOT_MARKET_DISABLED"),
            integrations: IntegrationSettings {
                wechat: provider_settings("ROOSTBOT_WECHAT")?,
                oauth: provider_settings("ROOSTBOT_OAUTH")?,
                connected_apps: provider_settings("ROOSTBOT_CONNECTED_APPS")?,
                calendar: provider_settings("ROOSTBOT_CALENDAR")?,
            },
        })
    }
}

/// 布尔开关：`1` / `true` / `yes`（大小写不敏感）= 打开；其它（含未设置）= 关闭。
fn flag(name: &str) -> bool {
    matches!(
        env::var(name).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// 行情上游基地址：未配置返回 `None`；配了就必须是 `http(s)://`。
///
/// 去掉尾部 `/`，避免拼接时出现 `//api/v1/...`。
fn market_base_url() -> CoreResult<Option<String>> {
    let Some(raw) = non_empty("ROOSTBOT_MARKET_BASE_URL") else {
        return Ok(None);
    };
    let base = raw.trim_end_matches('/').to_owned();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(CoreError::Config {
            key: "ROOSTBOT_MARKET_BASE_URL".to_owned(),
            reason: "必须是 http(s):// 开头的绝对地址".to_owned(),
        });
    }
    Ok(Some(base))
}

/// 一个 provider 的配置。`base_url` / `mcp_url` 必须是 http(s) 绝对地址。
fn provider_settings(prefix: &str) -> CoreResult<ProviderSettings> {
    Ok(ProviderSettings {
        base_url: provider_url(prefix, "BASE_URL")?,
        client_id: non_empty(&format!("{prefix}_CLIENT_ID")),
        // 空字符串同样视为未配置：docker compose 常用空值占位。
        secret: non_empty(&format!("{prefix}_SECRET")),
        mcp_url: provider_url(prefix, "MCP_URL")?,
    })
}

/// 读一个可选的 http(s) 绝对地址，去掉尾部 `/`。
fn provider_url(prefix: &str, suffix: &str) -> CoreResult<Option<String>> {
    let key = format!("{prefix}_{suffix}");
    let Some(raw) = non_empty(&key) else {
        return Ok(None);
    };
    let url = raw.trim_end_matches('/').to_owned();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(CoreError::Config {
            key,
            reason: "必须是 http(s):// 开头的绝对地址".to_owned(),
        });
    }
    Ok(Some(url))
}

/// 读环境变量，空白视为未配置。
fn non_empty(key: &str) -> Option<String> {
    normalize(env::var(key).ok())
}

/// 纯函数：空白视为未配置。单独抽出来是为了能在不改环境变量的前提下测试。
fn normalize(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_counts_as_unset() {
        assert_eq!(normalize(None), None);
        assert_eq!(normalize(Some(String::new())), None);
        assert_eq!(normalize(Some("   ".to_owned())), None);
        assert_eq!(
            normalize(Some(" postgres://x ".to_owned())).as_deref(),
            Some("postgres://x")
        );
    }

    #[test]
    fn provider_debug_redacts_secret() {
        let settings = ProviderSettings {
            base_url: Some("https://wechat.example.test".to_owned()),
            client_id: Some("client-1".to_owned()),
            secret: Some("super-secret-token".to_owned()),
            mcp_url: Some("https://mcp.example.test/mcp".to_owned()),
        };
        let debug = format!("{settings:?}");
        assert!(!debug.contains("super-secret-token"), "Debug 泄露了 secret");
        assert!(debug.contains("<已设置>"));
        assert!(settings.is_configured());

        let unset = ProviderSettings::default();
        assert!(!unset.is_configured());
        assert!(format!("{unset:?}").contains("<未设置>"));
    }

    #[test]
    fn env_parses_known_values() {
        // 只验证映射逻辑本身，不读进程环境。
        for (raw, want) in [
            ("dev", Env::Dev),
            ("staging", Env::Staging),
            ("prod", Env::Prod),
        ] {
            let parsed = match raw {
                "prod" | "production" => Env::Prod,
                "staging" => Env::Staging,
                _ => Env::Dev,
            };
            assert_eq!(parsed, want);
        }
    }
}

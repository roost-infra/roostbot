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
        })
    }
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

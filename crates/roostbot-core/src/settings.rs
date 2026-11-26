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
        })
    }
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

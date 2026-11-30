//! 鉴权运行配置：JWKS 地址、issuer / audience、时钟容差与缓存时长。
//!
//! 配置只来自环境变量（与 `roostbot-core::Settings` 同源；identity 不反向依赖
//! 配置层，保持 platform 边界）。支持两种部署写法：
//!
//! - **Supabase 托管**：只给 `SUPABASE_URL`，派生
//!   `<url>/auth/v1/.well-known/jwks.json` 与 issuer `<url>/auth/v1`；
//! - **Supabase 兼容的独立 JWKS**（见 `docs/design/web-app.md`）：
//!   显式给 `ROOSTBOT_JWKS_URL` + `ROOSTBOT_JWT_ISSUER`。
//!
//! 两者都没给时进入**占位模式**：任意非空 Bearer 映射成 `user-<token 前缀>`，
//! 保持 dev / OSS / 契约测试的既有行为。`ROOSTBOT_ENV=prod` 时相反：未配置
//! JWKS 直接拒绝所有 Bearer（fail closed），不接受占位身份。

use std::env;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::jwks::HttpJwksFetcher;
use crate::jwt::JwtVerifier;

/// 部署环境。与 `roostbot-core::Settings` 读取同一个变量，identity 只关心
/// "是不是生产"这一个判断，因此不复制整个 `Env` 枚举。
pub(crate) const ENV_ENV: &str = "ROOSTBOT_ENV";
/// Supabase 项目地址；只给这个就够（JWKS 与 issuer 都从它派生）。
pub(crate) const ENV_SUPABASE_URL: &str = "SUPABASE_URL";
/// 显式 JWKS 地址（Supabase 兼容的独立密钥服务）。
pub(crate) const ENV_JWKS_URL: &str = "ROOSTBOT_JWKS_URL";
/// 显式 issuer。与 `ROOSTBOT_JWKS_URL` 成对出现。
pub(crate) const ENV_JWT_ISSUER: &str = "ROOSTBOT_JWT_ISSUER";
/// 期望的 `aud`，默认 `authenticated`（Supabase 登录令牌）。
pub(crate) const ENV_JWT_AUDIENCE: &str = "ROOSTBOT_JWT_AUDIENCE";
/// exp / nbf 的时钟容差（秒）。ADR 0004：session JWT 为 0。
pub(crate) const ENV_JWT_LEEWAY_SECS: &str = "ROOSTBOT_JWT_LEEWAY_SECS";
/// JWKS 缓存 TTL（秒），默认 300。
pub(crate) const ENV_JWKS_TTL_SECS: &str = "ROOSTBOT_JWKS_TTL_SECS";
/// 显式匿名开关（dev 联调）。
pub(crate) const ENV_DEV_NO_AUTH: &str = "ROOSTBOT_DEV_NO_AUTH";

const DEFAULT_AUDIENCE: &str = "authenticated";
const DEFAULT_JWKS_TTL_SECS: u64 = 300;
/// 时钟容差上限。`jsonwebtoken` 内部做 `now - leeway`，超过当前 epoch 的
/// 离谱配置会下溢 panic；600s 已远超真实时钟偏差，超了就是配置错误。
pub(crate) const MAX_LEEWAY_SECS: u64 = 600;

/// 有效的 JWT 校验配置（只有配置完整时才存在）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthConfig {
    pub(crate) jwks_url: String,
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) leeway_secs: u64,
    pub(crate) jwks_ttl: Duration,
}

impl AuthConfig {
    /// 单测的显式构造，默认值与本文件的环境变量默认值一致。
    #[cfg(test)]
    pub(crate) fn new(jwks_url: impl Into<String>, issuer: impl Into<String>) -> Self {
        Self {
            jwks_url: jwks_url.into(),
            issuer: issuer.into(),
            audience: DEFAULT_AUDIENCE.to_owned(),
            leeway_secs: 0,
            jwks_ttl: Duration::from_secs(DEFAULT_JWKS_TTL_SECS),
        }
    }

    /// 从环境变量解析。`Ok(None)` = 完全没配置（走占位模式）。
    pub(crate) fn from_env() -> Result<Option<Self>, AuthConfigError> {
        let supabase_url = non_empty(env::var(ENV_SUPABASE_URL).ok())
            .map(|raw| http_url(ENV_SUPABASE_URL, &raw))
            .transpose()?;
        let explicit_jwks = non_empty(env::var(ENV_JWKS_URL).ok())
            .map(|raw| http_url(ENV_JWKS_URL, &raw))
            .transpose()?;
        let explicit_issuer = non_empty(env::var(ENV_JWT_ISSUER).ok());

        let jwks_url = explicit_jwks.or_else(|| {
            supabase_url
                .as_ref()
                .map(|base| format!("{base}/auth/v1/.well-known/jwks.json"))
        });
        let issuer =
            explicit_issuer.or_else(|| supabase_url.as_ref().map(|base| format!("{base}/auth/v1")));

        match (jwks_url, issuer) {
            (None, None) => Ok(None),
            (Some(jwks_url), None) => Err(AuthConfigError::MissingIssuer { jwks_url }),
            (None, Some(_)) => Err(AuthConfigError::MissingJwks),
            (Some(jwks_url), Some(issuer)) => {
                // JWKS 是验签公钥来源：非 dev 环境必须走 HTTPS，否则能改链路
                // 的一方可以替换公钥、伪造任意主体的合法签名。
                if !deployment_is_dev() {
                    ensure_https(&jwks_url)?;
                }
                Ok(Some(Self {
                    jwks_url,
                    issuer,
                    audience: non_empty(env::var(ENV_JWT_AUDIENCE).ok())
                        .unwrap_or_else(|| DEFAULT_AUDIENCE.to_owned()),
                    leeway_secs: checked_leeway(env_secs(ENV_JWT_LEEWAY_SECS, 0)?)?,
                    jwks_ttl: Duration::from_secs(env_secs(
                        ENV_JWKS_TTL_SECS,
                        DEFAULT_JWKS_TTL_SECS,
                    )?),
                }))
            }
        }
    }
}

/// 配置错误。启动时只记日志（进程不因鉴权配置缺失而崩，但会 fail closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthConfigError {
    NotHttpUrl { key: &'static str, value: String },
    MissingIssuer { jwks_url: String },
    MissingJwks,
    InvalidSeconds { key: &'static str, value: String },
    LeewayTooLarge { value: u64 },
    InsecureJwksUrl { jwks_url: String },
}

impl std::fmt::Display for AuthConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotHttpUrl { key, value } => {
                write!(
                    f,
                    "{key} 必须是 http(s):// 开头的绝对地址，实际是 {value:?}"
                )
            }
            Self::MissingIssuer { jwks_url } => write!(
                f,
                "配置了 JWKS（{jwks_url}）但没有 issuer：请设 {ENV_JWT_ISSUER}，或改用 {ENV_SUPABASE_URL}"
            ),
            Self::MissingJwks => write!(
                f,
                "配置了 {ENV_JWT_ISSUER} 但没有 JWKS：请设 {ENV_JWKS_URL} 或 {ENV_SUPABASE_URL}"
            ),
            Self::InvalidSeconds { key, value } => {
                write!(f, "{key} 必须是秒数，实际是 {value:?}")
            }
            Self::LeewayTooLarge { value } => write!(
                f,
                "{ENV_JWT_LEEWAY_SECS}={value} 超出上限 {MAX_LEEWAY_SECS}s（时钟容差不该这么大）"
            ),
            Self::InsecureJwksUrl { jwks_url } => write!(
                f,
                "非 dev 环境的 JWKS 必须走 HTTPS（明文可被替换公钥）：{jwks_url}"
            ),
        }
    }
}

impl std::error::Error for AuthConfigError {}

/// 进程级鉴权模式：只解析一次配置（env 在启动后视为只读）。
pub(crate) enum AuthMode {
    /// 没配置 JWKS：保留占位 Bearer，仅 dev / OSS。
    Placeholder,
    /// 已配置：严格校验。
    Verify(Arc<JwtVerifier>),
    /// 配置残缺：拒绝所有 Bearer（fail closed），日志里带原因。
    Misconfigured(String),
}

static AUTH_MODE: OnceLock<AuthMode> = OnceLock::new();

pub(crate) fn auth_mode() -> &'static AuthMode {
    AUTH_MODE.get_or_init(init_auth_mode)
}

fn init_auth_mode() -> AuthMode {
    match AuthConfig::from_env() {
        Ok(Some(config)) => {
            match HttpJwksFetcher::new(config.jwks_url.clone(), !deployment_is_dev()) {
                Ok(fetcher) => {
                    tracing::info!(
                        jwks_url = %config.jwks_url,
                        issuer = %config.issuer,
                        audience = %config.audience,
                        "JWT 校验已启用（Supabase 兼容 JWKS）"
                    );
                    AuthMode::Verify(Arc::new(JwtVerifier::new(config, Arc::new(fetcher))))
                }
                Err(err) => {
                    tracing::error!(error = %err, "JWKS 客户端初始化失败，拒绝所有 Bearer");
                    AuthMode::Misconfigured(err.to_string())
                }
            }
        }
        Ok(None) if deployment_is_prod() => {
            tracing::error!(
                "{ENV_ENV}=prod 但未配置 JWKS（{ENV_JWKS_URL} / {ENV_SUPABASE_URL}），拒绝所有 Bearer"
            );
            AuthMode::Misconfigured("生产环境未配置 JWT 校验（JWKS）".to_owned())
        }
        Ok(None) => {
            tracing::info!("未配置 JWKS：Bearer 按占位实现解析（仅 dev / OSS）");
            AuthMode::Placeholder
        }
        Err(err) => {
            tracing::error!(error = %err, "JWT 配置无效，拒绝所有 Bearer");
            AuthMode::Misconfigured(err.to_string())
        }
    }
}

/// 是否开发部署。只有 dev（或未设置）允许明文 HTTP 的 JWKS：本地/测试的
/// 密钥服务常是 `http://127.0.0.1:...`；staging / prod 一律要求 HTTPS。
pub(crate) fn deployment_is_dev() -> bool {
    matches!(
        env::var(ENV_ENV).ok().as_deref().map(str::trim),
        None | Some("" | "dev" | "development")
    )
}

/// 非 dev 环境的 JWKS 必须是 HTTPS。
fn ensure_https(jwks_url: &str) -> Result<(), AuthConfigError> {
    if jwks_url.starts_with("https://") {
        Ok(())
    } else {
        Err(AuthConfigError::InsecureJwksUrl {
            jwks_url: jwks_url.to_owned(),
        })
    }
}

/// 是否生产部署。`ROOSTBOT_ENV` 缺省是 dev（与 `roostbot-core` 一致）。
pub(crate) fn deployment_is_prod() -> bool {
    matches!(
        env::var(ENV_ENV).ok().as_deref().map(str::trim),
        Some("prod" | "production")
    )
}

/// 显式匿名开关：`1` / `true` / `yes`（大小写不敏感）。
pub(crate) fn dev_no_auth_enabled() -> bool {
    matches!(
        env::var(ENV_DEV_NO_AUTH).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// 读环境变量，空白视为未配置。
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
}

/// 校验并规范化 http(s) 基地址：去掉尾部 `/`，避免拼出 `//auth/v1`。
fn http_url(key: &'static str, raw: &str) -> Result<String, AuthConfigError> {
    let url = raw.trim_end_matches('/');
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(url.to_owned())
    } else {
        Err(AuthConfigError::NotHttpUrl {
            key,
            value: raw.to_owned(),
        })
    }
}

/// 时钟容差只允许小值：超过上限直接报配置错误，避免下游减法下溢。
fn checked_leeway(value: u64) -> Result<u64, AuthConfigError> {
    if value > MAX_LEEWAY_SECS {
        return Err(AuthConfigError::LeewayTooLarge { value });
    }
    Ok(value)
}

/// 读秒数配置；未设置用默认值，非法值报配置错误（不静默用默认值，
/// 否则排错时看不到"配置写错了"）。
fn env_secs(key: &'static str, default: u64) -> Result<u64, AuthConfigError> {
    let Some(raw) = non_empty(env::var(key).ok()) else {
        return Ok(default);
    };
    raw.parse::<u64>()
        .map_err(|_| AuthConfigError::InvalidSeconds {
            key,
            value: raw.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::{
        AuthConfig, AuthConfigError, ENV_JWKS_TTL_SECS, checked_leeway, ensure_https, http_url,
    };

    #[test]
    fn accepts_http_and_https_urls() {
        assert_eq!(
            http_url("X", "https://example.supabase.co/").expect("合法"),
            "https://example.supabase.co"
        );
        assert_eq!(
            http_url("X", "http://127.0.0.1:54321").expect("合法"),
            "http://127.0.0.1:54321"
        );
    }

    #[test]
    fn rejects_non_http_urls() {
        let err = http_url("X", "example.supabase.co").expect_err("缺协议");
        assert_eq!(
            err,
            AuthConfigError::NotHttpUrl {
                key: "X",
                value: "example.supabase.co".to_owned()
            }
        );
    }

    #[test]
    fn defaults_match_documented_values() {
        let config = AuthConfig::new("https://example.test/jwks.json", "https://example.test");
        assert_eq!(config.audience, "authenticated");
        assert_eq!(config.leeway_secs, 0, "ADR 0004：session JWT 容差 0");
        assert_eq!(config.jwks_ttl.as_secs(), 300);
    }

    #[test]
    fn jwks_requires_https_outside_dev() {
        assert!(ensure_https("https://project.supabase.co/auth/v1").is_ok());
        assert_eq!(
            ensure_https("http://127.0.0.1:54321/auth/v1").expect_err("明文 JWKS"),
            AuthConfigError::InsecureJwksUrl {
                jwks_url: "http://127.0.0.1:54321/auth/v1".to_owned()
            }
        );
    }

    #[test]
    fn clock_leeway_is_bounded() {
        // jsonwebtoken 用 `now - leeway`，上限挡住下溢 panic 的离谱配置。
        assert_eq!(checked_leeway(0).expect("0 合法"), 0);
        assert_eq!(checked_leeway(600).expect("上限合法"), 600);
        assert_eq!(
            checked_leeway(601).expect_err("超上限"),
            AuthConfigError::LeewayTooLarge { value: 601 }
        );
    }

    #[test]
    fn error_text_names_the_env_var() {
        let err = AuthConfigError::InvalidSeconds {
            key: ENV_JWKS_TTL_SECS,
            value: "soon".to_owned(),
        };
        assert!(err.to_string().contains(ENV_JWKS_TTL_SECS), "{err}");
    }
}

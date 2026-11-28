//! 浏览器 MCP 端点配置：从环境变量读、校验、交给下一批注册。
//!
//! 设计见 `docs/design/browser.md` §5。本批**只解析与校验**：
//! 不建 MCP server 行、不进工具面、不路由 `tools/call`（那是下一批，接
//! `mcp_direct.rs` 已有的 http 直连）。
//!
//! # 为什么端点必须是回环
//!
//! 浏览器 MCP 跑在沙箱里，且只绑容器回环（`--host 127.0.0.1`，见
//! `assets/browser/`）。控制面能拨到的只有两种：同机 docker 的宿主回环映射，
//! 或 daytona 的签发 preview。v1 只接受前者——preview 需要带 token 的 relay，
//! 而 relay 还没做。**不写"看起来支持远程"的代码**：非回环一律拒绝。
//!
//! 注意这里**不**复用页面出口白名单（[`crate::browser_policy::LOOPBACK_ALLOWED_PORTS`]）：
//! 那张表回答"页面的脚本能碰本地哪些应用"，是**默认拒绝、按需放行**；控制面的
//! MCP 端点反过来——回环就是它该在的地方，只拒这台机器的自用端口。两者方向相反，
//! 混用会让"8931 要不要进页面白名单"这种问题产生错误答案（不该进）。
//!
//! # 失败即启动失败
//!
//! 写错的环境变量**不静默回退成能力关闭**：运维会以为浏览器开着，实际每次调用
//! 都没有端点。`apps/server` 在启动时调用一次，`Err` 直接 `?` 出去。

use std::env;
use std::ffi::OsString;

use url::Url;

use crate::browser_policy::{is_loopback_host, is_service_port};

/// 端点的环境变量名。
pub const BROWSER_MCP_URL_ENV: &str = "ROOSTBOT_BROWSER_MCP_URL";

/// Playwright MCP 的默认端口（与 `assets/browser/entrypoint.sh` 的 `--port` 一致）。
pub const BROWSER_MCP_DEFAULT_PORT: u16 = 8931;

/// streamable HTTP 的默认路径。仅作文档/示例用：本批不重写用户给的路径。
pub const BROWSER_MCP_PATH: &str = "/mcp";

/// 解析成功、通过校验的浏览器 MCP 端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserMcpConfig {
    /// 控制面要拨的 streamable HTTP 地址（`http://127.0.0.1:8931/mcp`）。
    pub url: Url,
}

impl BrowserMcpConfig {
    /// 解析并校验一个端点 URL。
    ///
    /// # Errors
    /// URL 不合法、scheme 不受支持、带凭据、缺 host、端口不可用，或端点不是
    /// 回环（见 [`ConfigError`]）。
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let url = Url::parse(raw).map_err(|err| ConfigError::InvalidUrl {
            key: BROWSER_MCP_URL_ENV,
            reason: err.to_string(),
        })?;
        Self::validate(url)
    }

    /// 端点字符串（日志 / 后续 `mcp_direct` 的 `RpcEndpoint` 用）。
    #[must_use]
    pub fn endpoint(&self) -> &str {
        self.url.as_str()
    }

    /// 端点主机：IPv6 保留方括号（URL 的原义，交给拨号的库去拆）。
    #[must_use]
    pub fn host(&self) -> &str {
        self.url.host_str().unwrap_or_default()
    }

    /// 端点端口：显式端口，否则 scheme 的默认端口。
    #[must_use]
    pub fn port(&self) -> u16 {
        self.url
            .port_or_known_default()
            .unwrap_or(BROWSER_MCP_DEFAULT_PORT)
    }

    /// 校验顺序：scheme → 凭据 → host → 端口 → 回环。
    fn validate(url: Url) -> Result<Self, ConfigError> {
        match url.scheme() {
            // https 也收：同机 TLS 代理是部署自由，只要还在回环上。
            "http" | "https" => {}
            other => {
                return Err(ConfigError::UnsupportedScheme {
                    scheme: other.to_owned(),
                });
            }
        }
        // 凭据不进 URL：它会被日志、错误体、前端原样带出去。
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConfigError::EmbeddedCredentials);
        }
        let Some(host) = url.host_str() else {
            return Err(ConfigError::MissingHost);
        };
        let port = url
            .port_or_known_default()
            .ok_or(ConfigError::MissingPort)?;
        if port == 0 {
            return Err(ConfigError::InvalidPort { port });
        }
        // 这台机器自用的端口（引擎流 / 桥 / 出口代理 / Docker daemon …）不是端点。
        if is_service_port(port) {
            return Err(ConfigError::ServicePort { port });
        }
        if !is_loopback_host(host) {
            return Err(ConfigError::NotLoopback {
                host: host.to_owned(),
                port,
            });
        }
        Ok(Self { url })
    }
}

/// 端点配置错误。每个变体都是"启动失败"的理由，**不含原值**（URL 里可能有
/// token，错误体会被日志与前端带走）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// 环境变量不是合法的 UTF-8。
    #[error("{key} 不是合法的 UTF-8：{reason}")]
    NotUnicode {
        /// 变量名。
        key: &'static str,
        /// 底层原因（不含原值）。
        reason: String,
    },
    /// 不是合法的 URL。
    #[error("{key} 不是合法的 URL：{reason}")]
    InvalidUrl {
        /// 变量名。
        key: &'static str,
        /// `url` crate 的解析错误（不回显原值）。
        reason: String,
    },
    /// scheme 不是 http / https。
    #[error("不支持的 scheme {scheme:?}：浏览器 MCP 端点只接受 http / https")]
    UnsupportedScheme {
        /// URL 里的 scheme。
        scheme: String,
    },
    /// URL 里带了 `user:pass@`。
    #[error("URL 里不允许带凭据（user:pass@）：凭据会被日志与错误体带走")]
    EmbeddedCredentials,
    /// 没有 host。
    #[error("URL 缺少 host")]
    MissingHost,
    /// 既没有显式端口，也不是已知 scheme（`Url` 认为无从推断）。
    #[error("URL 缺少端口")]
    MissingPort,
    /// 端口 0：不是一个能拨的端点。
    #[error("端口 {port} 不可用")]
    InvalidPort {
        /// 出错的端口。
        port: u16,
    },
    /// 端口是这台机器的自用端口。
    #[error("端口 {port} 是这台机器的自用端口（引擎流 / 桥 / 出口代理 / daemon）")]
    ServicePort {
        /// 出错的端口。
        port: u16,
    },
    /// 不是回环端点。
    #[error("{host}:{port} 不是回环地址：v1 的浏览器 MCP 只接受本机端点")]
    NotLoopback {
        /// URL 里的 host。
        host: String,
        /// URL 里的端口。
        port: u16,
    },
}

/// 从环境变量读 `ROOSTBOT_BROWSER_MCP_URL`。
///
/// - 未配置（或空串）→ `Ok(None)`：浏览器能力关闭，不注册任何东西；
/// - 合法 → `Ok(Some(config))`；
/// - 非法 → `Err`：调用方（`apps/server`）应当让启动失败。
///
/// # Errors
/// 见 [`ConfigError`]。
pub fn browser_mcp_config_from_env() -> Result<Option<BrowserMcpConfig>, ConfigError> {
    config_from_os(|key| env::var_os(key))
}

/// [`browser_mcp_config_from_env`] 的可注入版本：测试不碰进程环境
/// （`std::env::set_var` 在 edition 2024 是 `unsafe`，这里禁止 `unsafe`）。
fn config_from_os<F>(lookup: F) -> Result<Option<BrowserMcpConfig>, ConfigError>
where
    F: FnOnce(&str) -> Option<OsString>,
{
    let Some(raw) = lookup(BROWSER_MCP_URL_ENV) else {
        return Ok(None);
    };
    let raw = raw.into_string().map_err(|raw| ConfigError::NotUnicode {
        key: BROWSER_MCP_URL_ENV,
        reason: format!("{:?}", raw.to_string_lossy()),
    })?;
    let trimmed = raw.trim();
    // 空串 = 没配（`ROOSTBOT_SANDBOX_PROVIDER=` 的既有约定），不是"配了个空 URL"。
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(BrowserMcpConfig::parse(trimmed)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_env_value(value: Option<&str>) -> Result<Option<BrowserMcpConfig>, ConfigError> {
        config_from_os(|_| value.map(OsString::from))
    }

    /// 未配置（或空串）→ 能力关闭，不报错。
    #[test]
    fn an_unset_variable_leaves_the_capability_off() {
        assert_eq!(from_env_value(None), Ok(None));
        assert_eq!(from_env_value(Some("")), Ok(None));
        assert_eq!(from_env_value(Some("   ")), Ok(None));
        // 真实的读取器也走同一条路：本测试进程没设这个变量。
        if env::var_os(BROWSER_MCP_URL_ENV).is_none() {
            assert_eq!(browser_mcp_config_from_env(), Ok(None));
        }
    }

    /// 合法端点：回环 + 非自用端口，http/https、IPv6、默认端口都收。
    #[test]
    fn a_loopback_endpoint_is_accepted() {
        for (raw, host, port) in [
            ("http://127.0.0.1:8931/mcp", "127.0.0.1", 8931_u16),
            ("http://localhost:8931/mcp", "localhost", 8931),
            ("http://[::1]:8931/mcp", "[::1]", 8931),
            ("http://127.0.0.1:18931/mcp", "127.0.0.1", 18931),
            ("https://127.0.0.1:8932/mcp", "127.0.0.1", 8932),
            // 没写端口 → scheme 默认端口（http=80，不是 MCP 的 8931）。
            ("http://127.0.0.1/mcp", "127.0.0.1", 80),
            ("https://localhost/mcp", "localhost", 443),
        ] {
            let config = BrowserMcpConfig::parse(raw).unwrap_or_else(|err| panic!("{raw}: {err}"));
            assert_eq!(config.host(), host, "{raw}");
            assert_eq!(config.port(), port, "{raw}");
            assert_eq!(config.endpoint(), raw);
        }
        // 环境变量这条路同样接受合法值。
        let config = from_env_value(Some("http://127.0.0.1:8931/mcp"))
            .expect("合法值不应报错")
            .expect("合法值应给出配置");
        assert_eq!(config.endpoint(), "http://127.0.0.1:8931/mcp");
    }

    /// 非法端点：每一种拒绝都有自己的变体，且都让启动失败。
    #[test]
    fn an_invalid_endpoint_fails_startup() {
        // 不是 URL。
        for raw in ["127.0.0.1:8931/mcp", "not a url", "://"] {
            assert!(
                matches!(
                    BrowserMcpConfig::parse(raw),
                    Err(ConfigError::InvalidUrl {
                        key: BROWSER_MCP_URL_ENV,
                        ..
                    })
                ),
                "{raw} 应报 InvalidUrl"
            );
        }
        // scheme。
        for raw in [
            "ftp://127.0.0.1/mcp",
            "file:///tmp/mcp",
            "ws://127.0.0.1:8931/mcp",
        ] {
            assert!(
                matches!(
                    BrowserMcpConfig::parse(raw),
                    Err(ConfigError::UnsupportedScheme { .. })
                ),
                "{raw} 应报 UnsupportedScheme"
            );
        }
        // 凭据。
        assert_eq!(
            BrowserMcpConfig::parse("http://user:pass@127.0.0.1:8931/mcp"),
            Err(ConfigError::EmbeddedCredentials)
        );
        // 这台机器的自用端口。
        for port in [9223, 9224, 9225, 2375] {
            assert_eq!(
                BrowserMcpConfig::parse(&format!("http://127.0.0.1:{port}/mcp")),
                Err(ConfigError::ServicePort { port })
            );
        }
        // 端口 0。
        assert_eq!(
            BrowserMcpConfig::parse("http://127.0.0.1:0/mcp"),
            Err(ConfigError::InvalidPort { port: 0 })
        );
        // 非回环：私网、meta、公网、docker 别名一律拒（v1 只接本机）。
        for raw in [
            "http://10.0.0.5:8931/mcp",
            "http://192.168.1.10:8931/mcp",
            "http://169.254.169.254/mcp",
            "http://[fd00::1]:8931/mcp",
            "http://browser.internal:8931/mcp",
            "http://host.docker.internal:18931/mcp",
        ] {
            assert!(
                matches!(
                    BrowserMcpConfig::parse(raw),
                    Err(ConfigError::NotLoopback { .. })
                ),
                "{raw} 应报 NotLoopback"
            );
        }
        // 环境变量这条路：非法值向上冒泡，不静默变成 None。
        assert!(from_env_value(Some("http://example.com:8931/mcp")).is_err());
        assert_eq!(
            from_env_value(Some("ftp://127.0.0.1/mcp")),
            Err(ConfigError::UnsupportedScheme {
                scheme: "ftp".to_owned()
            })
        );
    }

    /// 只读一次、读的是约定的那个键。
    #[test]
    fn the_environment_reader_asks_for_the_declared_key() {
        let asked = std::cell::Cell::new(false);
        let result = config_from_os(|key| {
            asked.set(key == BROWSER_MCP_URL_ENV);
            None
        });
        assert_eq!(result, Ok(None));
        assert!(asked.get(), "读取的键必须是 {BROWSER_MCP_URL_ENV}");
        assert_eq!(BROWSER_MCP_URL_ENV, "ROOSTBOT_BROWSER_MCP_URL");
    }

    /// 错误信息里不带端点原值（URL 可能带 token），也不带凭据。
    #[test]
    fn errors_do_not_echo_the_url() {
        let err =
            BrowserMcpConfig::parse("http://user:secret@127.0.0.1:8931/mcp").expect_err("应报凭据");
        assert!(!err.to_string().contains("secret"));
        let err = BrowserMcpConfig::parse("http://example.com:8931/mcp?token=abc123")
            .expect_err("应报非回环");
        assert!(!err.to_string().contains("abc123"));
        assert!(err.to_string().contains("example.com"));
    }

    /// 非 UTF-8 的值是配置错误（`OsString` 走同一路径）。
    #[cfg(unix)]
    #[test]
    fn a_non_unicode_value_is_refused() {
        use std::os::unix::ffi::OsStringExt;

        let raw = OsString::from_vec(vec![b'h', b't', b't', b'p', 0xff]);
        let result = config_from_os(|_| Some(raw));
        assert!(
            matches!(
                result,
                Err(ConfigError::NotUnicode {
                    key: BROWSER_MCP_URL_ENV,
                    ..
                })
            ),
            "{result:?}"
        );
    }
}

//! Console 服务间调用的配置。
//!
//! 三个环境变量，缺一不可：
//!
//! - `ROOSTBOT_CONSOLE_URL`：Console API 基地址，**可以带部署前缀**
//!   （线上是 `https://www.roostbots.com/console-api`）；
//! - `ROOSTBOT_CONSOLE_SERVICE_NAME`：HMAC 签名第一行，也是 Console
//!   `SERVICE_SECRETS` 里的服务键；
//! - `ROOSTBOT_CONSOLE_SERVICE_SECRET`：共享密钥的**原字符串**，不做解码，
//!   也不做 trim（只用 `trim().is_empty()` 判断是否配置）；前后空白属于密钥本身。
//!
//! 三个全空 = OSS 模式，返回 `None`，调用方应保持“惰性”（一次 Console 请求都不发）。
//! **部分配置是部署错误**，不是 OSS：漏配 secret 却把 URL 配上，静默退化成
//! OSS 会让额度门禁悄悄消失，所以这里直接报错。

use std::fmt;

use crate::sign::ConsoleSigner;

/// Console API 基地址（可带部署前缀）。
pub const URL_ENV: &str = "ROOSTBOT_CONSOLE_URL";
/// HMAC 签名第一行 / Console `SERVICE_SECRETS` 的服务键。
pub const SERVICE_NAME_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE_NAME";
/// 共享密钥的原始字符串（`openssl rand -hex 32` 的输出直接使用）。
pub const SERVICE_SECRET_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE_SECRET";

/// 配置错误。启动期应快速失败，不要带着错配置起飞。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// 只配了一部分：`0` 是缺失的环境变量名。
    #[error("Console 配置不完整：缺少 {0}")]
    Missing(&'static str),
    /// `ROOSTBOT_CONSOLE_URL` 不是 http(s) 绝对地址，或带了查询串 / 用户信息。
    ///
    /// 不回显原值：URL 里可能带 userinfo（密码），错误信息会被打日志。
    #[error(
        "ROOSTBOT_CONSOLE_URL 不是合法的 http(s) 绝对地址（不能带查询串 / fragment / 用户信息）"
    )]
    InvalidUrl,
    /// 服务名不是可见 ASCII（`HeaderValue` 与签名原文都要求）。
    #[error("ROOSTBOT_CONSOLE_SERVICE_NAME 必须是可见 ASCII（不含空格 / 控制字符）")]
    InvalidServiceName,
    /// 环境变量不是 UTF-8。`NotUnicode` 不能当成“没配置”，否则会静默进入 OSS。
    #[error("环境变量 {0} 不是合法的 UTF-8")]
    NotUnicode(&'static str),
    /// 公网地址用了明文 HTTP；只有 loopback 允许。
    #[error(
        "ROOSTBOT_CONSOLE_URL 的非回环地址必须使用 HTTPS（只有 localhost / 127.0.0.1 / ::1 允许 HTTP）"
    )]
    InsecureTransport,
}

/// Console 服务间调用配置。构造后只读；secret 不会出现在 `Debug` 输出里。
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleConfig {
    base_url: String,
    service_name: String,
    service_secret: String,
}

impl ConsoleConfig {
    /// 从进程环境加载：全空 → `Ok(None)`（OSS 模式），部分配置 / 非 UTF-8 → `Err`。
    pub fn from_env() -> Result<Option<Self>, ConfigError> {
        Self::from_values(
            env_value(URL_ENV)?,
            env_value(SERVICE_NAME_ENV)?,
            env_value(SERVICE_SECRET_ENV)?,
        )
    }

    /// [`Self::from_env`] 的可测试版本：用闭包提供环境变量，避免测试改进程环境。
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        Self::from_values(
            lookup(URL_ENV),
            lookup(SERVICE_NAME_ENV),
            lookup(SERVICE_SECRET_ENV),
        )
    }

    /// 合并三个环境变量的原始值：全空 = OSS；只配一部分 = 部署错误。
    fn from_values(
        url: Option<String>,
        name: Option<String>,
        secret: Option<String>,
    ) -> Result<Option<Self>, ConfigError> {
        let url = url
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let name = name
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        // secret 是原字符串：trim 只用来判断“是否配置”，不能改动 key 本身。
        let secret = secret.filter(|value| !value.trim().is_empty());
        match (url, name, secret) {
            (None, None, None) => Ok(None),
            (None, _, _) => Err(ConfigError::Missing(URL_ENV)),
            (_, None, _) => Err(ConfigError::Missing(SERVICE_NAME_ENV)),
            (_, _, None) => Err(ConfigError::Missing(SERVICE_SECRET_ENV)),
            (Some(url), Some(name), Some(secret)) => {
                Self::from_parts(&url, &name, &secret).map(Some)
            }
        }
    }

    /// 显式构造并校验。URL 允许带部署前缀，尾部 `/` 会被去掉。
    pub fn from_parts(
        base_url: &str,
        service_name: &str,
        service_secret: &str,
    ) -> Result<Self, ConfigError> {
        let base_url = normalize_base_url(base_url)?;
        let service_name = service_name.trim().to_owned();
        if !valid_service_name(&service_name) {
            return Err(ConfigError::InvalidServiceName);
        }
        if service_secret.trim().is_empty() {
            return Err(ConfigError::Missing(SERVICE_SECRET_ENV));
        }
        Ok(Self {
            base_url,
            service_name,
            service_secret: service_secret.to_owned(),
        })
    }

    /// 去掉尾部 `/` 的 Console 基地址。
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// HMAC 签名原文第一行。
    #[must_use]
    pub fn service_name(&self) -> &str {
        &self.service_name
    }

    /// 按本配置构造签名器。
    #[must_use]
    pub fn signer(&self) -> ConsoleSigner {
        ConsoleSigner::new(self.service_name.as_str(), self.service_secret.as_str())
    }
}

impl fmt::Debug for ConsoleConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleConfig")
            .field("base_url", &self.base_url)
            .field("service_name", &self.service_name)
            .field("service_secret", &"<redacted>")
            .finish()
    }
}

/// 读一个环境变量：只有 `NotPresent` 算“没配置”；`NotUnicode` 是部署错误。
///
/// 返回原始字符串（trim 在 [`ConsoleConfig::from_values`] 里按字段规则处理）。
fn env_value(key: &'static str) -> Result<Option<String>, ConfigError> {
    match std::env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::NotUnicode(key)),
    }
}

/// 校验基地址并去掉尾部 `/`。
fn normalize_base_url(raw: &str) -> Result<String, ConfigError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ConfigError::Missing(URL_ENV));
    }
    let url = reqwest::Url::parse(raw).map_err(|_| ConfigError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConfigError::InvalidUrl);
    }
    roostbot_core::transport::validate_base_url(raw).map_err(|err| match err {
        roostbot_core::transport::TransportError::Insecure => ConfigError::InsecureTransport,
        roostbot_core::transport::TransportError::InvalidUrl => ConfigError::InvalidUrl,
    })?;
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Console 服务名要放进 HTTP 头与签名原文：可见 ASCII 最稳。
fn valid_service_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        move |key| {
            pairs
                .iter()
                .find(|(name, _)| name.as_str() == key)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn all_unset_is_oss_mode() {
        assert_eq!(ConsoleConfig::from_lookup(|_| None).unwrap(), None);
        assert_eq!(
            ConsoleConfig::from_lookup(lookup(&[
                (URL_ENV, "  "),
                (SERVICE_NAME_ENV, ""),
                (SERVICE_SECRET_ENV, "\t"),
            ]))
            .unwrap(),
            None
        );
    }

    #[test]
    fn partial_configuration_is_an_error_not_oss() {
        assert_eq!(
            ConsoleConfig::from_lookup(lookup(&[(URL_ENV, "https://console.example")])),
            Err(ConfigError::Missing(SERVICE_NAME_ENV))
        );
        assert_eq!(
            ConsoleConfig::from_lookup(lookup(&[
                (URL_ENV, "https://console.example"),
                (SERVICE_NAME_ENV, "roostbot"),
            ])),
            Err(ConfigError::Missing(SERVICE_SECRET_ENV))
        );
        assert_eq!(
            ConsoleConfig::from_lookup(lookup(&[(SERVICE_SECRET_ENV, "s")])),
            Err(ConfigError::Missing(URL_ENV))
        );
    }

    #[test]
    fn full_configuration_is_parsed() {
        let config = ConsoleConfig::from_lookup(lookup(&[
            (URL_ENV, " https://www.roostbots.com/console-api/ "),
            (SERVICE_NAME_ENV, " roostbot "),
            (SERVICE_SECRET_ENV, " secret "),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(config.base_url(), "https://www.roostbots.com/console-api");
        assert_eq!(config.service_name(), "roostbot");
        assert_eq!(
            config
                .signer()
                .signed_headers("GET", "/p", b"", 1, "n")
                .service,
            "roostbot"
        );
    }

    #[test]
    fn secret_keeps_its_raw_bytes() {
        let spaced =
            ConsoleConfig::from_parts("https://console.example", "roostbot", " secret  ").unwrap();
        let plain =
            ConsoleConfig::from_parts("https://console.example", "roostbot", "secret").unwrap();
        assert_ne!(
            spaced
                .signer()
                .signed_headers("GET", "/p", b"", 1, "n")
                .signature,
            plain
                .signer()
                .signed_headers("GET", "/p", b"", 1, "n")
                .signature,
            "secret 的原始字节必须参与签名（Console 用原字符串做 HMAC key）"
        );
    }

    #[test]
    fn invalid_urls_are_rejected() {
        for raw in [
            "console.example",
            "ftp://console.example",
            "https://console.example?x=1",
            "https://console.example#frag",
            "https://user:pass@console.example",
            "http://console.example",
            "http://10.0.0.1:8080",
            "",
        ] {
            assert!(
                ConsoleConfig::from_parts(raw, "roostbot", "secret").is_err(),
                "{raw}"
            );
        }
    }

    #[test]
    fn loopback_http_is_allowed() {
        for raw in [
            "http://127.0.0.1:8080",
            "http://localhost:9000/console",
            "http://[::1]:8080",
        ] {
            assert!(
                ConsoleConfig::from_parts(raw, "roostbot", "secret").is_ok(),
                "{raw}"
            );
        }
    }

    #[test]
    fn service_name_must_be_visible_ascii() {
        assert_eq!(
            ConsoleConfig::from_parts("https://console.example", "roost bot", "secret"),
            Err(ConfigError::InvalidServiceName)
        );
        assert_eq!(
            ConsoleConfig::from_parts("https://console.example", "roost\u{4f60}", "secret"),
            Err(ConfigError::InvalidServiceName)
        );
    }

    #[test]
    fn empty_secret_is_rejected() {
        assert_eq!(
            ConsoleConfig::from_parts("https://console.example", "roostbot", "   "),
            Err(ConfigError::Missing(SERVICE_SECRET_ENV))
        );
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let config =
            ConsoleConfig::from_parts("https://console.example", "roostbot", "super-secret")
                .unwrap();
        let debug = format!("{config:?}");
        assert!(debug.contains("https://console.example"));
        assert!(debug.contains("roostbot"));
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }
}

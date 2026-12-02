//! 外部集成配置（批次 12b）：`roost-console` 转发地址，以及已废弃的市场清单路径。
//!
//! 为什么不放进 [`crate::Settings`]：`Settings` 是每个批次都要加字段的中心结构
//! （教训见 `docs/design/api-modularization.md`）。集成相关的地址单独一个结构，
//! 新增一个集成只动这里 + 一个 `AppState::builder(..).with_integrations(..)`，
//! 既有测试的 `Settings { … }` 字面量不用跟着改。
//!
//! 语义与 `Settings::market_base_url` 一致：
//! - **空字符串等于没配置**（docker compose / CI 常用空值占位）；
//! - 配了就必须是 `http(s)://` 绝对地址，否则启动期直接报错（不带着错配置起飞）。

use std::env;
use std::path::PathBuf;

use crate::error::CoreResult;

/// 计费转发目标（`roost-console`）。未配置 → `GET /api/v1/billing/roost` 回 503。
pub const CONSOLE_BASE_URL_ENV: &str = "ROOSTBOT_CONSOLE_BASE_URL";

/// 市场静态清单路径（已废弃：`GET /api/v1/marketplace` 自 issue #34 起读编进
/// 二进制的 `assets/plugins/`，不再读这个文件）。
///
/// 字段保留是为了不改 `Settings { … }` 的构造点与既有部署配置；解析逻辑与测试
/// 仍在，但**对响应没有任何影响**。
pub const MARKETPLACE_FILE_ENV: &str = "ROOSTBOT_MARKETPLACE_FILE";

/// 默认市场清单文件名。**文件不存在不是错误**（保留常量以兼容旧配置）。
pub const DEFAULT_MARKETPLACE_FILE: &str = "marketplace.json";

/// 外部集成配置。构造后只读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Integrations {
    /// `roost-console` 基地址（去掉尾部 `/`）。`None` = 未配置。
    pub console_base_url: Option<String>,
    /// 旧市场清单路径。issue #34 之后路由不再读它，仅保留配置形状兼容。
    pub marketplace_file: PathBuf,
}

impl Default for Integrations {
    fn default() -> Self {
        Self {
            console_base_url: None,
            marketplace_file: PathBuf::from(DEFAULT_MARKETPLACE_FILE),
        }
    }
}

impl Integrations {
    /// 从环境变量加载。启动期调用一次（配置错了要快速失败）。
    pub fn from_env() -> CoreResult<Self> {
        Ok(Self {
            console_base_url: base_url(CONSOLE_BASE_URL_ENV)?,
            marketplace_file: non_empty(MARKETPLACE_FILE_ENV)
                .map_or_else(|| PathBuf::from(DEFAULT_MARKETPLACE_FILE), PathBuf::from),
        })
    }

    /// 计费转发是否可用（路由层据此回 503 而不是编一个空账单）。
    #[must_use]
    pub fn console_configured(&self) -> bool {
        self.console_base_url.is_some()
    }
}

/// 基地址：未配置返回 `None`；配了就必须是 `http(s)://`，并去掉尾部 `/`。
fn base_url(key: &str) -> CoreResult<Option<String>> {
    base_url_value(key, non_empty(key))
}

fn base_url_value(key: &str, raw: Option<String>) -> CoreResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let base = raw.trim_end_matches('/').to_owned();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(crate::error::CoreError::Config {
            key: key.to_owned(),
            reason: "必须是 http(s):// 开头的绝对地址".to_owned(),
        });
    }
    crate::transport::validate_base_url(&base).map_err(|err| crate::error::CoreError::Config {
        key: key.to_owned(),
        reason: err.to_string(),
    })?;
    Ok(Some(base))
}

fn non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_no_console_and_a_relative_marketplace_file() {
        let integrations = Integrations::default();
        assert!(!integrations.console_configured());
        assert_eq!(
            integrations.marketplace_file,
            PathBuf::from(DEFAULT_MARKETPLACE_FILE)
        );
    }

    #[test]
    fn remote_http_is_rejected_and_loopback_http_is_allowed() {
        match base_url_value(
            CONSOLE_BASE_URL_ENV,
            Some("http://console.example".to_owned()),
        ) {
            Err(crate::error::CoreError::Config { key, reason }) => {
                assert_eq!(key, CONSOLE_BASE_URL_ENV);
                assert!(reason.contains("HTTPS"), "{reason}");
            }
            other => panic!("应拒绝非回环 HTTP: {other:?}"),
        }
        assert_eq!(
            base_url_value(
                CONSOLE_BASE_URL_ENV,
                Some("http://127.0.0.1:8080/".to_owned())
            )
            .unwrap(),
            Some("http://127.0.0.1:8080".to_owned())
        );
        assert_eq!(
            base_url_value(
                CONSOLE_BASE_URL_ENV,
                Some("https://console.example/".to_owned())
            )
            .unwrap(),
            Some("https://console.example".to_owned())
        );
    }

    #[test]
    fn env_names_are_documented_and_stable() {
        // 环境变量名是运维契约：改名等于让部署悄悄失效。
        assert_eq!(CONSOLE_BASE_URL_ENV, "ROOSTBOT_CONSOLE_BASE_URL");
        assert_eq!(MARKETPLACE_FILE_ENV, "ROOSTBOT_MARKETPLACE_FILE");
        assert_eq!(DEFAULT_MARKETPLACE_FILE, "marketplace.json");
    }
}

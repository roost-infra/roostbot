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
use std::fmt;
use std::path::PathBuf;

use crate::error::CoreResult;

/// Console 基地址（`roost-console`）。未配置 → `GET /api/v1/billing/roost` 返回
/// `{enabled:false, available:false}`，模型 tier 降级到本地 `users.plan_tier`。
pub const CONSOLE_BASE_URL_ENV: &str = "ROOSTBOT_CONSOLE_BASE_URL";

/// 本服务在 Console `SERVICE_SECRETS` 里的服务名；缺省 `roostbot`。
pub const CONSOLE_SERVICE_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE";

/// Console `SERVICE_SECRETS` 里该服务名对应的密钥（标准 base64）。
///
/// 未配置密钥时不能调 `POST /api/auth/validate`：计费接口返回
/// `{enabled:true, available:false}`，tier 降级到本地值，**不伪造余额**。
pub const CONSOLE_SERVICE_SECRET_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE_SECRET";

/// 与 Console 注册的服务名缺省值一致。
pub const DEFAULT_CONSOLE_SERVICE: &str = "roostbot";

/// 市场静态清单路径（已废弃：`GET /api/v1/marketplace` 自 issue #34 起读编进
/// 二进制的 `assets/plugins/`，不再读这个文件）。
///
/// 字段保留是为了不改 `Settings { … }` 的构造点与既有部署配置；解析逻辑与测试
/// 仍在，但**对响应没有任何影响**。
pub const MARKETPLACE_FILE_ENV: &str = "ROOSTBOT_MARKETPLACE_FILE";

/// 默认市场清单文件名。**文件不存在不是错误**（保留常量以兼容旧配置）。
pub const DEFAULT_MARKETPLACE_FILE: &str = "marketplace.json";

/// 服务间调用 Console 的凭据。
///
/// 密钥只以 base64 形态保存（Console `SERVICE_SECRETS` 的格式），由
/// `roostbot-billing` 在构造请求时解码。`Debug` 显式脱敏，避免启动日志把
/// 服务密钥打出来。
#[derive(Clone, PartialEq, Eq)]
pub struct ConsoleService {
    name: String,
    secret_base64: String,
}

impl ConsoleService {
    /// 服务名 / 密钥任一为空返回 `None`（空字符串在部署里等于未配置）。
    #[must_use]
    pub fn new(name: impl Into<String>, secret_base64: impl Into<String>) -> Option<Self> {
        let name = name.into().trim().to_owned();
        let secret_base64 = secret_base64.into().trim().to_owned();
        (!name.is_empty() && !secret_base64.is_empty()).then_some(Self {
            name,
            secret_base64,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 标准 base64 密钥；调用方解码失败时按"Console 不可用"降级。
    #[must_use]
    pub fn secret_base64(&self) -> &str {
        &self.secret_base64
    }
}

impl fmt::Debug for ConsoleService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleService")
            .field("name", &self.name)
            .field("secret", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// 外部集成配置。构造后只读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Integrations {
    /// `roost-console` 基地址（去掉尾部 `/`）。`None` = 未配置。
    pub console_base_url: Option<String>,
    /// 服务名 + 密钥；只有 base URL 与密钥都配置时才有值。
    ///
    /// 只有 base URL 没有密钥是**部署配置不完整**：计费接口仍会说明
    /// `enabled:true, available:false`，不会静默伪造余额。
    pub console_service: Option<ConsoleService>,
    /// 旧市场清单路径。issue #34 之后路由不再读它，仅保留配置形状兼容。
    pub marketplace_file: PathBuf,
}

impl Default for Integrations {
    fn default() -> Self {
        Self {
            console_base_url: None,
            console_service: None,
            marketplace_file: PathBuf::from(DEFAULT_MARKETPLACE_FILE),
        }
    }
}

impl Integrations {
    /// 从环境变量加载。启动期调用一次（配置错了要快速失败）。
    pub fn from_env() -> CoreResult<Self> {
        let console_base_url = base_url(CONSOLE_BASE_URL_ENV)?;
        let console_service = if console_base_url.is_some() {
            non_empty(CONSOLE_SERVICE_SECRET_ENV).and_then(|secret| {
                ConsoleService::new(
                    non_empty(CONSOLE_SERVICE_ENV)
                        .unwrap_or_else(|| DEFAULT_CONSOLE_SERVICE.to_owned()),
                    secret,
                )
            })
        } else {
            None
        };
        Ok(Self {
            console_base_url,
            console_service,
            marketplace_file: non_empty(MARKETPLACE_FILE_ENV)
                .map_or_else(|| PathBuf::from(DEFAULT_MARKETPLACE_FILE), PathBuf::from),
        })
    }

    /// Console 是否配置了基地址（路由层据此区分 disabled 与可用数据）。
    #[must_use]
    pub fn console_configured(&self) -> bool {
        self.console_base_url.is_some()
    }

    /// 能调 `POST /api/auth/validate` 吗（基地址 + 服务密钥都齐）。
    #[must_use]
    pub fn console_validate_configured(&self) -> bool {
        self.console_base_url.is_some() && self.console_service.is_some()
    }
}

/// 基地址：未配置返回 `None`；配了就必须是 `http(s)://`，并去掉尾部 `/`。
fn base_url(key: &str) -> CoreResult<Option<String>> {
    let Some(raw) = non_empty(key) else {
        return Ok(None);
    };
    let base = raw.trim_end_matches('/').to_owned();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(crate::error::CoreError::Config {
            key: key.to_owned(),
            reason: "必须是 http(s):// 开头的绝对地址".to_owned(),
        });
    }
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
        assert!(!integrations.console_validate_configured());
        assert!(integrations.console_service.is_none());
        assert_eq!(
            integrations.marketplace_file,
            PathBuf::from(DEFAULT_MARKETPLACE_FILE)
        );
    }

    #[test]
    fn env_names_are_documented_and_stable() {
        // 环境变量名是运维契约：改名等于让部署悄悄失效。
        assert_eq!(CONSOLE_BASE_URL_ENV, "ROOSTBOT_CONSOLE_BASE_URL");
        assert_eq!(CONSOLE_SERVICE_ENV, "ROOSTBOT_CONSOLE_SERVICE");
        assert_eq!(
            CONSOLE_SERVICE_SECRET_ENV,
            "ROOSTBOT_CONSOLE_SERVICE_SECRET"
        );
        assert_eq!(DEFAULT_CONSOLE_SERVICE, "roostbot");
        assert_eq!(MARKETPLACE_FILE_ENV, "ROOSTBOT_MARKETPLACE_FILE");
        assert_eq!(DEFAULT_MARKETPLACE_FILE, "marketplace.json");
    }

    #[test]
    fn console_service_debug_never_prints_the_secret() {
        let service = ConsoleService::new("roostbot", "c2VjcmV0").expect("非空");
        let debug = format!("{service:?}");
        assert!(debug.contains("roostbot"));
        assert!(!debug.contains("c2VjcmV0"), "{debug}");
        assert!(debug.contains("<redacted>"));
    }
}

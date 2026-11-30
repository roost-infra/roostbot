//! Console 客户端错误与分类。
//!
//! Console 的错误体是 `{"error":{"code":"...","message":"..."}}`；解析失败时
//! 退化为有界原文（最多 200 字符），不会把整段响应塞进错误里。
//!
//! 分类规则与 #192 / #230 对齐：
//!
//! | HTTP | 含义 | 可重试 | 配置错 |
//! |---|---|---|---|
//! | 401 / 403 | secret 不对 / 服务 scope 未开通 / 产品未启用 | 是（修好配置后） | 是 |
//! | 402 | 余额不足（充值后可重试） | 是 | 否 |
//! | 404 | 用户还没 org / 没有可释放的租约 | 是 | 否 |
//! | 408 / 425 | 超时类 | 是 | 否 |
//! | 429 | 产品月上限 / 限流 | 是（看 `Retry-After`） | 否 |
//! | 409 | 租约已结算 | 否 | 否 |
//! | 其余 4xx | 请求本身有问题 | 否 | 否 |
//! | 5xx / 网络 | 服务端 / 传输故障 | 是 | 否 |

use std::fmt;
use std::time::Duration;

use http::StatusCode;
use serde::Deserialize;

/// Console 错误体里的结构化信息（`code` / `message`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConsoleErrorBody {
    code: Option<String>,
    message: Option<String>,
}

impl ConsoleErrorBody {
    /// Console 的错误码，例如 `product_cap` / `insufficient_credits`。
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// Console 的错误描述。非结构化响应时是有界原文。
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    fn new(code: Option<String>, message: Option<String>) -> Self {
        Self {
            code: code.map(|value| bounded(&value)),
            message: message.map(|value| bounded(&value)),
        }
    }

    /// 解析 Console 错误体；失败时把有界原文放进 `message`。
    pub(crate) fn parse(bytes: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct Wire {
            error: Detail,
        }
        #[derive(Deserialize)]
        struct Detail {
            #[serde(default)]
            code: Option<String>,
            #[serde(default)]
            message: Option<String>,
        }

        if let Ok(Wire { error }) = serde_json::from_slice::<Wire>(bytes) {
            return Self::new(error.code, error.message);
        }
        let text = bounded(&String::from_utf8_lossy(bytes));
        Self {
            code: None,
            message: (!text.is_empty()).then_some(text),
        }
    }
}

impl fmt::Display for ConsoleErrorBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.code, &self.message) {
            (Some(code), Some(message)) => write!(f, "{code}: {message}"),
            (Some(code), None) => f.write_str(code),
            (None, Some(message)) => f.write_str(message),
            (None, None) => f.write_str("无错误体"),
        }
    }
}

/// Console 客户端错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum ConsoleError {
    /// Console 未配置（OSS 模式）。调用方应映射成 503，**不能**当成成功跳过。
    #[error("Console 未配置（OSS 模式）")]
    Unconfigured,
    /// 网络 / 超时 / 读响应失败。
    #[error("Console 不可达：{0}")]
    Unavailable(String),
    /// 2xx 但响应体不是本 crate 认识的 JSON。
    #[error("Console 返回非法响应：{0}")]
    InvalidResponse(String),
    /// 发请求前就发现的非法参数（例如 NaN / 负金额）。
    #[error("Console 请求参数非法：{0}")]
    InvalidRequest(String),
    /// Console 给了非 2xx；按 `status` 分类。
    #[error("Console 返回 HTTP {status}（{body}）")]
    Http {
        /// HTTP 状态码。
        status: StatusCode,
        /// Console 的结构化错误体。
        body: ConsoleErrorBody,
        /// 429 的 `Retry-After`（秒）；其它状态为 `None`。
        retry_after: Option<Duration>,
    },
}

impl ConsoleError {
    /// Console 的 HTTP 状态码（未发出请求 / 传输失败时为 `None`）。
    #[must_use]
    pub fn status(&self) -> Option<StatusCode> {
        if let Self::Http { status, .. } = self {
            Some(*status)
        } else {
            None
        }
    }

    /// Console 错误体里的 `code`。
    #[must_use]
    pub fn code(&self) -> Option<&str> {
        if let Self::Http { body, .. } = self {
            body.code()
        } else {
            None
        }
    }

    /// 人可读的错误描述（用于日志；不要直接回给前端）。
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Http { body, .. } => body.message(),
            Self::Unavailable(message)
            | Self::InvalidResponse(message)
            | Self::InvalidRequest(message) => Some(message),
            Self::Unconfigured => None,
        }
    }

    /// 稍后重试是否可能成功。
    ///
    /// 401/403 也算可重试：修好 secret / 开通 scope 后同一请求就能过，但在这
    /// 之前重试没有意义（见 [`Self::is_configuration_error`]）。
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Unavailable(_) | Self::InvalidResponse(_) => true,
            Self::Unconfigured | Self::InvalidRequest(_) => false,
            Self::Http { status, .. } => {
                matches!(status.as_u16(), 401 | 402 | 403 | 404 | 408 | 425 | 429)
                    || status.is_server_error()
            }
        }
    }

    /// 部署配置问题（未配置 / secret 不对 / 服务 scope 未开通）。
    #[must_use]
    pub fn is_configuration_error(&self) -> bool {
        match self {
            Self::Unconfigured => true,
            Self::Http { status, .. } => matches!(status.as_u16(), 401 | 403),
            _ => false,
        }
    }

    /// 409：租约已结算（release 幂等成功的一种）。
    #[must_use]
    pub fn is_already_settled(&self) -> bool {
        matches!(self, Self::Http { status, .. } if status.as_u16() == 409)
    }

    /// 402：余额不足。
    #[must_use]
    pub fn is_insufficient_credits(&self) -> bool {
        matches!(self, Self::Http { status, .. } if status.as_u16() == 402)
    }

    /// 429 的退避时间。
    ///
    /// 只解析 `Retry-After` 的 delta-seconds 形式（Console 兼容层本身不发这个头；
    /// 网关可能补秒数）。HTTP-date 形式返回 `None`——本客户端不为此引入日期解析依赖。
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        if let Self::Http { retry_after, .. } = self {
            *retry_after
        } else {
            None
        }
    }
}

/// 把错误文本截到 200 个字符（按字符而不是字节，避免切坏 UTF-8）。
fn bounded(value: &str) -> String {
    value.trim().chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16) -> ConsoleError {
        ConsoleError::Http {
            status: StatusCode::from_u16(status).unwrap(),
            body: ConsoleErrorBody::default(),
            retry_after: None,
        }
    }

    #[test]
    fn parses_console_error_body() {
        let body = ConsoleErrorBody::parse(
            br#"{"error":{"code":"product_cap","message":"product monthly cap reached"}}"#,
        );
        assert_eq!(body.code(), Some("product_cap"));
        assert_eq!(body.message(), Some("product monthly cap reached"));
    }

    #[test]
    fn falls_back_to_bounded_raw_body() {
        let long = "x".repeat(500);
        let body = ConsoleErrorBody::parse(long.as_bytes());
        assert_eq!(body.code(), None);
        assert_eq!(body.message().unwrap().chars().count(), 200);
    }

    #[test]
    fn empty_body_has_no_message() {
        let body = ConsoleErrorBody::parse(b"   ");
        assert_eq!(body.code(), None);
        assert_eq!(body.message(), None);
        assert_eq!(body.to_string(), "无错误体");
    }

    #[test]
    fn retryable_statuses_follow_the_console_contract() {
        for status in [401, 402, 403, 404, 408, 425, 429, 500, 502, 503] {
            let err = http(status);
            assert!(err.is_retryable(), "HTTP {status} 应可重试");
        }
        for status in [400, 409, 410, 422] {
            let err = http(status);
            assert!(!err.is_retryable(), "HTTP {status} 不应重试");
        }
        assert!(ConsoleError::Unavailable("timeout".to_owned()).is_retryable());
        assert!(!ConsoleError::Unconfigured.is_retryable());
    }

    #[test]
    fn configuration_errors_are_401_403_and_unconfigured() {
        assert!(ConsoleError::Unconfigured.is_configuration_error());
        assert!(http(401).is_configuration_error());
        assert!(http(403).is_configuration_error());
        assert!(!http(402).is_configuration_error());
        assert!(!http(404).is_configuration_error());
    }

    #[test]
    fn conflict_means_already_settled() {
        assert!(http(409).is_already_settled());
        assert!(!http(409).is_retryable());
        assert!(!http(200).is_already_settled());
    }

    #[test]
    fn payment_required_is_insufficient_credits() {
        assert!(http(402).is_insufficient_credits());
        assert!(!http(429).is_insufficient_credits());
    }

    #[test]
    fn retry_after_is_carried_on_http_errors_only() {
        let err = ConsoleError::Http {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: ConsoleErrorBody::default(),
            retry_after: Some(Duration::from_secs(7)),
        };
        assert_eq!(err.retry_after(), Some(Duration::from_secs(7)));
        assert_eq!(http(429).retry_after(), None);
        assert_eq!(
            ConsoleError::Unavailable("x".to_owned()).retry_after(),
            None
        );
    }

    #[test]
    fn status_and_code_are_exposed() {
        let err = ConsoleError::Http {
            status: StatusCode::FORBIDDEN,
            body: ConsoleErrorBody::new(
                Some("product_disabled".to_owned()),
                Some("product is not enabled".to_owned()),
            ),
            retry_after: None,
        };
        assert_eq!(err.status(), Some(StatusCode::FORBIDDEN));
        assert_eq!(err.code(), Some("product_disabled"));
        assert_eq!(err.message(), Some("product is not enabled"));
        assert!(err.is_configuration_error());
    }
}

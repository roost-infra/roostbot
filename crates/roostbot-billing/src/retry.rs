//! 账单失败的重试分类（issue #231）。
//!
//! **分类是账单语义，不是 HTTP 语义**：worker 只按这个结果落库，不自己解析文案。
//!
//! | 结果 | 含义 | worker 动作 |
//! |---|---|---|
//! | [`RetryClass::Retryable`] | 网络 / 5xx / 401/402/403/404 / 2xx 非 JSON | 保持 pending，退避重试 |
//! | [`RetryClass::AlreadySettled`] | 409 | 按成功处理（幂等去重） |
//! | [`RetryClass::Permanent`] | 其余 4xx | settled + error，留痕不丢 |

use crate::error::ConsoleError;

/// 一次账单上报失败该怎么处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// 可重试：网络不可达、5xx，以及 issue #231 点名的 401/402/403/404。
    Retryable,
    /// 409：Console 认为已经结算过，按成功处理。
    AlreadySettled,
    /// 其余 4xx：重试不会成功，落库为 settled + error，留痕不丢。
    Permanent,
}

impl RetryClass {
    /// 稳定的 label 取值（指标 / 日志用）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::AlreadySettled => "already_settled",
            Self::Permanent => "permanent",
        }
    }
}

/// HTTP 状态 → 账单重试分类。
///
/// issue #231 明确：**401/402/403/404 可重试**（可能是配置 / 账户状态在 Console
/// 侧还没就绪），其余 4xx 不重试（400 是请求形状错，429 是产品上限，重试只是
/// 烧队列），5xx 可重试。409 对 release 表示"已结算过"，不是失败。
#[must_use]
pub fn classify_status(status: u16) -> RetryClass {
    match status {
        409 => RetryClass::AlreadySettled,
        401..=404 | 500..=599 => RetryClass::Retryable,
        _ => RetryClass::Permanent,
    }
}

/// 把客户端错误映射成账单重试分类。
#[must_use]
pub fn classify_error(error: &ConsoleError) -> RetryClass {
    match error {
        // 传输层失败：重试可能成功。
        ConsoleError::Unavailable(_) => RetryClass::Retryable,
        // 未配置 / 非法请求：配置或请求形状没修好之前，重试同一请求不会变好。
        ConsoleError::Unconfigured | ConsoleError::InvalidRequest(_) => RetryClass::Permanent,
        // 2xx 但不是认识的 JSON：常见于 Console 前面的代理返回 HTML 维护页 /
        // 网关错误页，是**瞬时**故障；`ConsoleError::is_retryable()` 也把这一变体
        // 当作可重试。若在这里归为 Permanent，一次代理抖动就会把可计费用量永久
        // 标成 settled，违反 issue #231 的“失败不丢账单”。
        ConsoleError::InvalidResponse(_) => RetryClass::Retryable,
        ConsoleError::Http { status, .. } => classify_status(status.as_u16()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn http(status: u16) -> ConsoleError {
        ConsoleError::Http {
            status: http::StatusCode::from_u16(status).unwrap(),
            body: crate::error::ConsoleErrorBody::default(),
            retry_after: None,
        }
    }

    /// issue #231 点名的四个状态可重试；其余 4xx 不重试；409 已结算。
    #[test]
    fn retry_classification_matches_the_billing_contract() {
        for status in [401, 402, 403, 404] {
            assert_eq!(
                classify_status(status),
                RetryClass::Retryable,
                "HTTP {status} 必须可重试"
            );
        }
        for status in [400, 405, 409, 410, 422, 429] {
            let expected = if status == 409 {
                RetryClass::AlreadySettled
            } else {
                RetryClass::Permanent
            };
            assert_eq!(classify_status(status), expected, "HTTP {status}");
        }
        for status in [500, 502, 503, 504] {
            assert_eq!(classify_status(status), RetryClass::Retryable);
        }
    }

    #[test]
    fn client_errors_are_classified_by_billing_semantics() {
        assert_eq!(
            classify_error(&ConsoleError::Unavailable("timeout".to_owned())),
            RetryClass::Retryable
        );
        assert_eq!(
            classify_error(&ConsoleError::Unconfigured),
            RetryClass::Permanent
        );
        assert_eq!(
            classify_error(&ConsoleError::InvalidRequest("bad".to_owned())),
            RetryClass::Permanent
        );
        assert_eq!(
            classify_error(&ConsoleError::InvalidResponse("html".to_owned())),
            RetryClass::Retryable,
            "2xx 非 JSON 多来自代理维护页，必须和 is_retryable() 一致保持可重试"
        );
        assert_eq!(classify_error(&http(409)), RetryClass::AlreadySettled);
        assert_eq!(classify_error(&http(402)), RetryClass::Retryable);
        assert_eq!(classify_error(&http(400)), RetryClass::Permanent);
        // retry_after 不改变分类，只是 worker 的退避提示。
        let rate_limited = ConsoleError::Http {
            status: http::StatusCode::TOO_MANY_REQUESTS,
            body: crate::error::ConsoleErrorBody::default(),
            retry_after: Some(Duration::from_secs(7)),
        };
        assert_eq!(classify_error(&rate_limited), RetryClass::Permanent);
    }

    #[test]
    fn labels_are_stable() {
        assert_eq!(RetryClass::Retryable.as_str(), "retryable");
        assert_eq!(RetryClass::AlreadySettled.as_str(), "already_settled");
        assert_eq!(RetryClass::Permanent.as_str(), "permanent");
    }
}

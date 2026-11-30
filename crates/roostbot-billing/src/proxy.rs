//! `GET /api/v1/billing/roost` 的透明转发：调用 Console 的 validate 接口（#234）。
//!
//! 只查询：不建计费表、不缓存、不算账。凭据是调用方的 `Authorization`，
//! 原样带给 Console（同一信任域）；本 crate 不存储用户的计费凭据。
//!
//! #234 落地前先按 issue 形状固定 validate 路径；不要转发本服务同名的
//! `/api/v1/billing/roost`——Console 并不提供这个路径。

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, StatusCode, header};
use reqwest::Client;

use crate::client::VALIDATE_PATH;

/// 交互式读，宁可快速失败让前端重试。
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 计费转发错误。API 层把它映射成 503/502。
#[derive(Debug, thiserror::Error)]
pub enum BillingClientError {
    /// 没有配置 Console base URL。
    #[error("console 未配置")]
    Unconfigured,
    /// 上游不可达 / 超时 / 读响应失败。
    #[error("console 不可用: {0}")]
    Unavailable(String),
}

/// 原样透传的上游响应。
#[derive(Debug)]
pub struct UpstreamResponse {
    /// 上游状态码。
    pub status: StatusCode,
    /// 上游 `Content-Type`。
    pub content_type: Option<HeaderValue>,
    /// 上游 `Retry-After`。
    pub retry_after: Option<HeaderValue>,
    /// 上游原始响应体。
    pub body: Bytes,
}

/// 计费代理客户端。连接池只建一次（每个实例复用）。
#[derive(Debug, Clone)]
pub struct ConsoleBillingClient {
    base_url: String,
    http: Client,
}

impl ConsoleBillingClient {
    /// `base_url` 已由调用方从配置读出；空串视为未配置。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            http: Client::builder()
                .timeout(UPSTREAM_TIMEOUT)
                .user_agent("roostbot-billing-proxy")
                .build()
                .expect("构造 HTTP 客户端失败"),
        }
    }

    /// `GET {base}/api/auth/validate`（Console validate，#234）。
    ///
    /// `authorization` 是调用方的 Bearer 原值，原样带给 Console（同一信任域）；
    /// Console 据此 resolve 用户所属组织，未登录/无组织时回 401/403，本服务原样透传。
    pub async fn fetch_validate(
        &self,
        authorization: Option<&str>,
    ) -> Result<UpstreamResponse, BillingClientError> {
        let base = self.base_url.trim_end_matches('/');
        if base.is_empty() {
            return Err(BillingClientError::Unconfigured);
        }
        let url = format!("{base}{VALIDATE_PATH}");
        let mut request = self
            .http
            .get(url)
            .header(header::ACCEPT, "application/json");
        if let Some(authorization) = authorization {
            request = request.header(header::AUTHORIZATION, authorization);
        }
        let upstream = request
            .send()
            .await
            .map_err(|err| BillingClientError::Unavailable(err.to_string()))?;
        let status = upstream.status();
        let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
        let retry_after = upstream.headers().get(header::RETRY_AFTER).cloned();
        let body = upstream
            .bytes()
            .await
            .map_err(|err| BillingClientError::Unavailable(err.to_string()))?;
        Ok(UpstreamResponse {
            status,
            content_type,
            retry_after,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_base_url_is_unconfigured_and_makes_no_request() {
        let client = ConsoleBillingClient::new("");
        assert!(matches!(
            client.fetch_validate(None).await,
            Err(BillingClientError::Unconfigured)
        ));
    }
}

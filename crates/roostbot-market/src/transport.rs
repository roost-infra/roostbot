//! HTTP 传输层：可注入，便于离线测试。
//!
//! [`HttpTransport`] 只有"GET 一个 URL、拿回状态 / 字节 / `Retry-After`"这一件事，
//! 所以测试可以注入一个按 URL 回放录制 fixture 的假实现，**一次网络都不打**。
//!
//! 生产实现 [`ReqwestTransport`]：
//! - 默认**跟随环境代理**（reqwest 的默认行为）；
//! - `ROOSTBOT_MARKET_NO_PROXY=1` 时 `.no_proxy()`（与
//!   `ROOSTBOT_PROVIDER_NO_PROXY` 语义相同，但这是行情自己的开关，避免互相牵连）；
//! - 超时 8s：行情是交互式读，宁可快速失败。

use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::RETRY_AFTER;

use crate::error::MarketError;

/// 行情直连的兜底超时。
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// 关掉行情请求的环境代理的开关。
pub const NO_PROXY_ENV: &str = "ROOSTBOT_MARKET_NO_PROXY";

/// `ROOSTBOT_MARKET_NO_PROXY` 的取值解析。空白 / `0` / `false` = 不关代理。
///
/// 与 `roostbot-providers` 的 `no_proxy_enabled` 同一套取值，但独立解析：
/// 行情直连东方财富，不该被 provider 的代理策略牵连。
#[must_use]
pub fn no_proxy_enabled(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

/// 一次上游响应。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP 状态码。
    pub status: u16,
    /// 原始响应体（由调用方解析 JSON）。
    pub body: Vec<u8>,
    /// 上游 `Retry-After`（秒）。
    pub retry_after_secs: Option<u64>,
}

/// 可注入的 HTTP 传输。
#[async_trait]
pub trait HttpTransport: Send + Sync + std::fmt::Debug {
    /// GET `url`。网络错误 / 超时返回 [`MarketError::Upstream`]。
    async fn get(&self, url: &str) -> Result<HttpResponse, MarketError>;

    /// 带请求头的 GET。
    ///
    /// 新浪行情**必须**带 `Referer: https://finance.sina.com.cn`，否则 403。
    /// 默认实现忽略请求头、退化成 [`Self::get`]：注入的假传输只需要实现
    /// `get` 也能跑（测试不关心请求头时）。
    async fn get_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, MarketError> {
        let _ = headers;
        self.get(url).await
    }
}

/// reqwest 实现（生产用）。
#[derive(Debug)]
pub struct ReqwestTransport {
    /// 构造失败时保留原因，`get` 统一报 `Upstream`，构造本身不 panic。
    client: Result<reqwest::Client, String>,
}

impl ReqwestTransport {
    /// 按环境构造：默认跟随环境代理；`ROOSTBOT_MARKET_NO_PROXY=1` 时直连。
    #[must_use]
    pub fn from_env() -> Self {
        let mut builder = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .user_agent("roostbot-market-native");
        if no_proxy_enabled(std::env::var(NO_PROXY_ENV).ok().as_deref()) {
            builder = builder.no_proxy();
        }
        Self {
            client: builder.build().map_err(|err| err.to_string()),
        }
    }

    /// 测试 / 宿主显式注入 client。
    #[must_use]
    pub fn new(client: reqwest::Client) -> Self {
        Self { client: Ok(client) }
    }
}

impl ReqwestTransport {
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<HttpResponse, MarketError> {
        let response = request
            .send()
            .await
            .map_err(|err| MarketError::upstream(format!("请求行情上游失败：{err}")))?;
        let status = response.status().as_u16();
        let retry_after_secs = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|raw| raw.trim().parse::<u64>().ok());
        let body = response
            .bytes()
            .await
            .map_err(|err| MarketError::upstream(format!("读取行情上游响应失败：{err}")))?
            .to_vec();
        Ok(HttpResponse {
            status,
            body,
            retry_after_secs,
        })
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
        let client = self.http_client()?;
        self.send(client.get(url)).await
    }

    async fn get_with_headers(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, MarketError> {
        let client = self.http_client()?;
        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.send(request).await
    }
}

impl ReqwestTransport {
    fn http_client(&self) -> Result<&reqwest::Client, MarketError> {
        self.client
            .as_ref()
            .map_err(|err| MarketError::upstream(format!("构造行情 HTTP 客户端失败：{err}")))
    }
}

/// 拉一次 GBK 正文（腾讯 / 新浪的行情接口都是 GBK，不是 UTF-8）。
///
/// 状态码分类与东财 provider 一致：429 → [`MarketError::RateLimited`]，其余
/// 4xx → [`MarketError::Rejected`]，非 2xx → [`MarketError::Upstream`]。
/// `label` 只出现在错误文案里，方便定位是哪个源。
pub(crate) async fn fetch_gbk(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(&str, &str)],
    label: &str,
) -> Result<String, MarketError> {
    let response = transport.get_with_headers(url, headers).await?;
    let status = response.status;
    if status == 429 {
        return Err(MarketError::RateLimited {
            retry_after_secs: response
                .retry_after_secs
                .unwrap_or(crate::eastmoney::DEFAULT_RETRY_AFTER_SECS),
        });
    }
    if (400..500).contains(&status) {
        return Err(MarketError::Rejected { status });
    }
    if !(200..300).contains(&status) {
        return Err(MarketError::status(status, format!("{label}返回 {status}")));
    }
    let (text, _, _) = encoding_rs::GBK.decode(&response.body);
    Ok(text.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy_flag_parsing() {
        for on in ["1", "true", "TRUE", "yes", " YES "] {
            assert!(no_proxy_enabled(Some(on)), "{on} 应该打开");
        }
        for off in ["", "0", "false", "no", "off"] {
            assert!(!no_proxy_enabled(Some(off)), "{off} 应该保持默认");
        }
        assert!(!no_proxy_enabled(None));
    }
}

//! SEC 文档抓取（issue #201）。
//!
//! `/api/v1/sec-proxy/document` 只允许 **HTTPS 的 sec.gov 域**（含子域），并且
//! 重定向逐跳校验——只校验入口 URL 会被一个 302 绕过，把请求送进内网。
//! 这是 SSRF 的唯一闸门；网络层不额外暴露代理配置。
//!
//! 抓取被抽成 [`SecFetcher`] trait：契约测试注入假实现，成功路径（PDF / HTML
//! 的安全响应头）不需要真的打 sec.gov。

use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use url::Url;

/// 单份文档的上限。SEC 的 10-K 通常几 MiB；32 MiB 足够，同时挡住"读到内存耗尽"。
pub const MAX_DOCUMENT_BYTES: usize = 32 * 1024 * 1024;

const USER_AGENT: &str = "roostbot-sec-proxy/0.1 (contact@roostbot.example)";

/// 一次成功抓取的结果。
#[derive(Debug, Clone)]
pub struct FetchedDocument {
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// 抓取失败。内容类型校验在 handler（它决定状态码与安全头）。
#[derive(Debug, thiserror::Error)]
pub enum SecFetchError {
    #[error("SEC 请求失败: {0}")]
    Request(String),
    #[error("SEC 返回状态码 {0}")]
    Status(u16),
    #[error("SEC 文档超过 {MAX_DOCUMENT_BYTES} 字节上限")]
    TooLarge,
}

#[async_trait]
pub trait SecFetcher: Send + Sync + std::fmt::Debug {
    /// 抓取一个已经过 [`validate_document_url`] 的地址。
    async fn fetch(&self, url: &str) -> Result<FetchedDocument, SecFetchError>;
}

/// URL 不在白名单 / 形状不安全时的原因（handler 翻成 400 或 403）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlRejection {
    /// 不是绝对 URL、不是 https、带凭据或非 443 端口。
    UnsafeShape,
    /// host 不在 `sec.gov` 白名单里。
    HostNotAllowed,
}

/// 校验入口 URL：https、无凭据、默认端口、host 是 sec.gov 或子域。
pub fn validate_document_url(raw: &str) -> Result<Url, UrlRejection> {
    let url = Url::parse(raw).map_err(|_| UrlRejection::UnsafeShape)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.port(), None | Some(443))
    {
        return Err(UrlRejection::UnsafeShape);
    }
    if !url.host_str().is_some_and(host_allowed) {
        return Err(UrlRejection::HostNotAllowed);
    }
    Ok(url)
}

fn is_allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.port(), None | Some(443))
        && url.host_str().is_some_and(host_allowed)
}

/// `sec.gov` 本身及其子域（`www.sec.gov` / `data.sec.gov` / `efts.sec.gov` …）。
#[must_use]
pub fn host_allowed(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "sec.gov" || host.ends_with(".sec.gov")
}

/// 生产实现：reqwest，逐跳校验重定向，流式读取并限制大小。
#[derive(Debug, Clone)]
pub struct HttpSecFetcher {
    client: reqwest::Client,
}

impl Default for HttpSecFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpSecFetcher {
    #[must_use]
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            // 只跟随仍落在白名单里的 https 跳转；其余就地停住（由下面的状态码兜底）。
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.stop()
                } else if is_allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

#[async_trait]
impl SecFetcher for HttpSecFetcher {
    async fn fetch(&self, url: &str) -> Result<FetchedDocument, SecFetchError> {
        let parsed = Url::parse(url)
            .map_err(|err| SecFetchError::Request(format!("SEC url 非法: {err}")))?;
        let response = self
            .client
            .get(parsed)
            .send()
            .await
            .map_err(|err| SecFetchError::Request(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(SecFetchError::Status(status.as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_DOCUMENT_BYTES as u64)
        {
            return Err(SecFetchError::TooLarge);
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| SecFetchError::Request(err.to_string()))?;
            if body.len().saturating_add(chunk.len()) > MAX_DOCUMENT_BYTES {
                return Err(SecFetchError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(FetchedDocument { content_type, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sec_gov_over_https_is_allowed() {
        assert!(validate_document_url("https://www.sec.gov/Archives/edgar/data/1/a.htm").is_ok());
        assert!(validate_document_url("https://sec.gov/x").is_ok());
        assert!(validate_document_url("https://data.sec.gov/x").is_ok());
        assert_eq!(
            validate_document_url("http://www.sec.gov/x"),
            Err(UrlRejection::UnsafeShape)
        );
        assert_eq!(
            validate_document_url("https://www.sec.gov.evil.example/x"),
            Err(UrlRejection::HostNotAllowed)
        );
        assert_eq!(
            validate_document_url("https://127.0.0.1/x"),
            Err(UrlRejection::HostNotAllowed)
        );
        assert_eq!(
            validate_document_url("https://user@www.sec.gov/x"),
            Err(UrlRejection::UnsafeShape)
        );
        assert_eq!(
            validate_document_url("https://www.sec.gov:8443/x"),
            Err(UrlRejection::UnsafeShape)
        );
        assert_eq!(
            validate_document_url("not a url"),
            Err(UrlRejection::UnsafeShape)
        );
    }

    #[test]
    fn host_matching_is_case_insensitive_and_requires_a_label_boundary() {
        assert!(host_allowed("WWW.SEC.GOV"));
        assert!(host_allowed("www.sec.gov."));
        assert!(!host_allowed("notsec.gov"));
        assert!(!host_allowed("sec.gov.evil.example"));
    }
}

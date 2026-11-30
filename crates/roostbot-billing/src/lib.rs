//! Roost Console 计费边界。
//!
//! **只做客户端**：不建账本、不算钱；Console 是钱包/订单/价格的唯一真相。
//! 当前提供两件事：
//! 1. `GET /api/v1/billing/roost` 的代理：调用 Console 的 **validate** 接口
//!    （状态码/响应体原样透传）；
//! 2. 服务间 HMAC 签名（`X-Roost-Service/Timestamp/Nonce/Signature`），
//!    供 #230 的 validate / lease / usage 调用复用。
//!
//! 本 crate 不依赖 `roostbot-api`；API 只做状态装配与错误映射。

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use sha2::{Digest, Sha256};

/// Console 的 validate 接口（#234）：凭用户 Bearer 返回该用户/组织的套餐权益。
///
/// #234 落地前先按 issue 形状固定此路径；不要转发本服务同名的
/// `/api/v1/billing/roost`——Console 并不提供这个路径。
pub const VALIDATE_PATH: &str = "/api/auth/validate";
/// 交互式读，宁可快速失败让前端重试。
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 计费客户端错误。API 层把它映射成 503/502。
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
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub retry_after: Option<HeaderValue>,
    pub body: bytes::Bytes,
}

/// 计费代理客户端。连接池只建一次（每个实例复用）。
#[derive(Debug, Clone)]
pub struct ConsoleBillingClient {
    base_url: String,
    http: reqwest::Client,
}

impl ConsoleBillingClient {
    /// `base_url` 已由调用方从配置读出；空串视为未配置。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            http: reqwest::Client::builder()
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

/// 服务间调用的 HMAC 签名。
///
/// 输入与 Console 的兼容层一致：`service\nts\nnonce\nmethod\npath\nsha256(body)`，
/// 输出头 `X-Roost-Service` / `X-Roost-Timestamp` / `X-Roost-Nonce` /
/// `X-Roost-Signature`。签名是十六进制小写。
#[derive(Debug, Clone)]
pub struct ConsoleHmac {
    service: String,
    secret: Vec<u8>,
}

impl ConsoleHmac {
    #[must_use]
    pub fn new(service: impl Into<String>, secret: impl Into<Vec<u8>>) -> Self {
        Self {
            service: service.into(),
            secret: secret.into(),
        }
    }

    /// 生成签名头。`timestamp` 秒级 Unix；`nonce` 由调用方保证一次性。
    #[must_use]
    pub fn headers(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        timestamp: i64,
        nonce: &str,
    ) -> HeaderMap {
        let body_hash = hex_lower(&Sha256::digest(body));
        let signing = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            self.service,
            timestamp,
            nonce,
            method.to_uppercase(),
            path,
            body_hash
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC 接受任意 key");
        mac.update(signing.as_bytes());
        let signature = hex_lower(&mac.finalize().into_bytes());

        let mut headers = HeaderMap::new();
        let entries = [
            ("x-roost-service", self.service.clone()),
            ("x-roost-timestamp", timestamp.to_string()),
            ("x-roost-nonce", nonce.to_owned()),
            ("x-roost-signature", signature),
        ];
        for (name, value) in entries {
            headers.insert(
                name,
                HeaderValue::from_str(&value).expect("签名头都是 ASCII"),
            );
        }
        headers
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("写字符串不会失败");
    }
    out
}

/// 签名密钥的推荐编码：32 字节 base64（Console `SERVICE_SECRETS` 的格式）。
#[must_use]
pub fn decode_secret(base64_secret: &str) -> Option<Vec<u8>> {
    STANDARD.decode(base64_secret.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_deterministic_and_covers_method_path_body() {
        let hmac = ConsoleHmac::new("roostbot", b"secret".to_vec());
        let a = hmac.headers("GET", "/api/auth/validate", b"", 1_700_000_000, "n1");
        let b = hmac.headers("GET", "/api/auth/validate", b"", 1_700_000_000, "n1");
        assert_eq!(a.get("x-roost-signature"), b.get("x-roost-signature"));
        let c = hmac.headers("GET", "/api/auth/validate", b"x", 1_700_000_000, "n1");
        assert_ne!(a.get("x-roost-signature"), c.get("x-roost-signature"));
        assert_eq!(a.get("x-roost-service").unwrap(), "roostbot");
    }

    #[test]
    fn decode_secret_reads_base64() {
        let encoded = STANDARD.encode(b"12345678901234567890123456789012");
        assert_eq!(decode_secret(&encoded).unwrap().len(), 32);
        assert!(decode_secret("not base64!!").is_none());
    }
}

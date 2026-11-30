//! Roost Console 计费边界。
//!
//! **只做客户端**：不建账本、不算钱；Console 是钱包/订单/价格的唯一真相。
//! 当前提供三件事：
//! 1. `POST /api/auth/validate` 的服务间调用（`X-User-Id` + HMAC 签名）；
//! 2. 服务间 HMAC 签名（`X-Roost-Service/Timestamp/Nonce/Signature`）；
//! 3. 把 validate 的套餐/额度字段映射成前端 `PlanPanel` 的形状。
//!
//! **不再把用户 Bearer 原样转发到 Console**：Console 没有
//! `/api/v1/billing/roost`，钱包/套餐的真相是 validate（issue #234）。
//! Console client 的完整能力（lease / usage）由 #230 补齐；这里先落
//! validate 这一条最小依赖面。
//!
//! 本 crate 不依赖 `roostbot-api`；API 只做状态装配与错误映射。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Console 的校验端点（服务签名 + `X-User-Id`）。
pub const VALIDATE_PATH: &str = "/api/auth/validate";
/// 交互式读，宁可快速失败让前端重试。
pub const VALIDATE_TIMEOUT: Duration = Duration::from_secs(10);
/// 与 dsalpha 一致：套餐/钱包页只查 `chat` 配额，避免顺手改动其它配额。
pub const QUOTA_CHECK: &str = "chat";

/// 计费客户端错误。API 层把不可达/解析失败降级成 `available:false`，
/// 上游的 4xx/5xx 原样返回（那是 Console 对这次查询的回答）。
#[derive(Debug, thiserror::Error)]
pub enum BillingClientError {
    /// 没有配置 Console base URL。
    #[error("console 未配置")]
    Unconfigured,
    /// 上游不可达 / 超时 / 读响应失败。
    #[error("console 不可用: {0}")]
    Unavailable(String),
    /// 上游返回非 2xx。
    #[error("console 返回 {status}")]
    Status {
        status: StatusCode,
        content_type: Option<HeaderValue>,
        retry_after: Option<HeaderValue>,
        body: bytes::Bytes,
    },
    /// 2xx 但不是 validate 的形状（不猜、不伪造余额）。
    #[error("console validate 响应无法解析: {0}")]
    InvalidResponse(String),
}

/// validate 返回的配额段。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConsoleQuota {
    #[serde(default)]
    pub remaining_credits: Option<serde_json::Number>,
    #[serde(default)]
    pub credit_limit: Option<serde_json::Number>,
    #[serde(default)]
    pub used_credits: Option<serde_json::Number>,
    #[serde(default)]
    pub allowed: Option<bool>,
}

/// validate 里与套餐/tier 有关的部分。
///
/// Console 可能把它们包在 `{user: …}` 或 `{data: …}` 下；[`parse_validate`]
/// 两种都认。字段全部可选：缺字段时由调用方降级，不编造。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ValidateResponse {
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub plan_display_name: Option<String>,
    #[serde(default)]
    pub access_tier: Option<i64>,
    #[serde(default)]
    pub quota: Option<ConsoleQuota>,
}

impl ValidateResponse {
    /// 展示名优先；没有展示名时退回 plan code。
    #[must_use]
    pub fn plan_name(&self) -> Option<&str> {
        self.plan_display_name.as_deref().or(self.plan.as_deref())
    }

    /// Console 的 `access_tier` → 本地 tier（负数按 0：本地目录没有"负档"）。
    #[must_use]
    pub fn access_tier_u32(&self) -> Option<u32> {
        self.access_tier
            .and_then(|tier| u32::try_from(tier.max(0)).ok())
    }
}

/// 把 validate 的响应体解析成 [`ValidateResponse`]。
///
/// 顶层与 `{user: …}` / `{data: …}` 两种包装都接受；不是 JSON 对象则报错。
pub fn parse_validate(body: &[u8]) -> Result<ValidateResponse, BillingClientError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|err| BillingClientError::InvalidResponse(err.to_string()))?;
    if !value.is_object() {
        return Err(BillingClientError::InvalidResponse(
            "响应不是 JSON 对象".to_owned(),
        ));
    }
    let payload = value
        .get("user")
        .or_else(|| value.get("data"))
        .unwrap_or(&value);
    serde_json::from_value(payload.clone())
        .map_err(|err| BillingClientError::InvalidResponse(err.to_string()))
}

/// Console 服务间 validate 客户端。连接池只建一次（每个实例复用）。
#[derive(Debug, Clone)]
pub struct ConsoleClient {
    base_url: String,
    hmac: ConsoleHmac,
    http: reqwest::Client,
}

impl ConsoleClient {
    /// `base_url` 已由调用方从配置读出；空串视为未配置。
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        service: impl Into<String>,
        secret: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            hmac: ConsoleHmac::new(service, secret),
            http: reqwest::Client::builder()
                .timeout(VALIDATE_TIMEOUT)
                .user_agent("roostbot-console-client")
                .build()
                .expect("构造 HTTP 客户端失败"),
        }
    }

    /// `POST {base}/api/auth/validate`，`check_quota=chat`。
    ///
    /// 身份来自服务签名 + `X-User-Id`，**不转发调用方的用户 Bearer**。
    pub async fn validate_user(
        &self,
        user_id: &str,
    ) -> Result<ValidateResponse, BillingClientError> {
        let base = self.base_url.trim_end_matches('/');
        if base.is_empty() {
            return Err(BillingClientError::Unconfigured);
        }
        if user_id.trim().is_empty() {
            return Err(BillingClientError::Unavailable(
                "缺少 user id，无法调用 validate".to_owned(),
            ));
        }

        let body = format!(r#"{{"check_quota":"{QUOTA_CHECK}"}}"#);
        let timestamp = unix_timestamp();
        let nonce = nonce();
        let mut headers =
            self.hmac
                .headers("POST", VALIDATE_PATH, body.as_bytes(), timestamp, &nonce);
        headers.insert(
            "x-user-id",
            HeaderValue::from_str(user_id)
                .map_err(|err| BillingClientError::Unavailable(format!("非法 user id: {err}")))?,
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));

        let upstream = self
            .http
            .post(format!("{base}{VALIDATE_PATH}"))
            .headers(headers)
            .body(body)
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
        if !status.is_success() {
            return Err(BillingClientError::Status {
                status,
                content_type,
                retry_after,
                body,
            });
        }
        parse_validate(&body)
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

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// 一次性 nonce：纳秒时间 + 进程内单调计数（同纳秒内并发也不会撞）。
fn nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{nanos}-{}", COUNTER.fetch_add(1, Ordering::Relaxed))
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

    #[test]
    fn parse_validate_accepts_flat_and_wrapped_payloads() {
        let flat = br#"{
            "plan_display_name": "Pro",
            "access_tier": 2,
            "quota": {"remaining_credits": 100, "credit_limit": 38000,
                      "used_credits": 37900, "allowed": true}
        }"#;
        let parsed = parse_validate(flat).expect("顶层形状");
        assert_eq!(parsed.plan_name(), Some("Pro"));
        assert_eq!(parsed.access_tier_u32(), Some(2));
        assert_eq!(
            parsed.quota.expect("quota").remaining_credits,
            Some(serde_json::Number::from(100))
        );

        let wrapped = br#"{"user":{"plan":"dsalpha_plus","access_tier":1}}"#;
        let parsed = parse_validate(wrapped).expect("user 包装");
        assert_eq!(parsed.plan_name(), Some("dsalpha_plus"));
        assert_eq!(parsed.access_tier_u32(), Some(1));
        assert!(parse_validate(b"[]").is_err(), "数组不是 validate 响应");
    }

    #[test]
    fn negative_access_tier_clamps_to_zero() {
        let parsed = parse_validate(br#"{"access_tier":-1}"#).expect("合法 JSON");
        assert_eq!(parsed.access_tier_u32(), Some(0));
    }
}

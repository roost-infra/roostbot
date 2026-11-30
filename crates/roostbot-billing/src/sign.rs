//! 服务间 HMAC 签名：与 Console Go 的 `auth.SignService` 逐字节一致。
//!
//! 签名原文（见 Console `docs/SERVICE-AUTH.md`）：
//!
//! ```text
//! service + "\n" +
//! timestamp + "\n" +
//! nonce + "\n" +
//! METHOD + "\n" +
//! requestURI + "\n" +
//! hex(sha256(body))
//! ```
//!
//! 用 secret 做 HMAC-SHA256，输出小写十六进制。`requestURI` 是**客户端实际请求的
//! 公开路径**：基地址带部署前缀时也要带（例如 `https://host/console-api` 上的
//! `/console-api/api/auth/validate`）。Console 的 nginx 会剥掉前缀，它的
//! `signingPathPrefixes` 也接受带前缀的签名，所以签自己请求的那条路径即可。
//!
//! secret 是 Console `SERVICE_SECRETS` 里的**原字符串**，按字节直接作为 HMAC key。
//! `openssl rand -hex 32` 生成的是 64 个十六进制字符，不需要 base64/hex 解码——
//! 先解码再签名会导致 401。
//!
//! 5 分钟时钟窗口与 nonce 一次性是 Console 服务端的校验；本模块只负责把
//! 时间戳 / nonce 放进签名并带在头上。

use std::fmt;
use std::fmt::Write as _;

use hmac::{Hmac, KeyInit, Mac};
use http::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};

/// `X-Roost-Service`：Console 用来查 `SERVICE_SECRETS` 的服务名。
pub const SERVICE_HEADER: &str = "x-roost-service";
/// `X-Roost-Timestamp`：秒级 Unix 时间戳。
pub const TIMESTAMP_HEADER: &str = "x-roost-timestamp";
/// `X-Roost-Nonce`：一次性随机串（Console 要求 8–128 字符）。
pub const NONCE_HEADER: &str = "x-roost-nonce";
/// `X-Roost-Signature`：签名的小写十六进制。
pub const SIGNATURE_HEADER: &str = "x-roost-signature";
/// `X-User-Id`：服务代用户调用时带的用户 ID（不参与签名）。
pub const USER_ID_HEADER: &str = "x-user-id";

type HmacSha256 = Hmac<Sha256>;

/// 一组已签好的请求头。时间戳 / nonce 与实际请求一起返回，便于测试断言。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    /// `X-Roost-Service` 的值。
    pub service: String,
    /// `X-Roost-Timestamp` 的值（秒级 Unix 时间戳）。
    pub timestamp: i64,
    /// `X-Roost-Nonce` 的值。
    pub nonce: String,
    /// `X-Roost-Signature` 的值（小写十六进制）。
    pub signature: String,
}

impl SignedHeaders {
    /// 转成可直接挂到请求上的 [`HeaderMap`]。
    ///
    /// 值的合法性由调用方保证：服务名在配置期已校验为可见 ASCII，时间戳是
    /// 数字，nonce / 签名是十六进制。
    #[must_use]
    pub fn into_header_map(self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let entries = [
            (SERVICE_HEADER, self.service),
            (TIMESTAMP_HEADER, self.timestamp.to_string()),
            (NONCE_HEADER, self.nonce),
            (SIGNATURE_HEADER, self.signature),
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

/// Console 签名器。`service` 是签名原文第一行，`secret` 是共享密钥的原始字节。
///
/// 不派生 `Debug`：`secret` 是密钥，任何 `{:?}` 输出都必须脱敏。
#[derive(Clone)]
pub struct ConsoleSigner {
    service: String,
    secret: Vec<u8>,
}

impl fmt::Debug for ConsoleSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsoleSigner")
            .field("service", &self.service)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl ConsoleSigner {
    /// `service` 必须是 Console `SERVICE_SECRETS` 里的键（可见 ASCII）；
    /// `secret` 按字节使用，**不要**先 base64 / hex 解码。
    #[must_use]
    pub fn new(service: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            secret: secret.into().into_bytes(),
        }
    }

    /// 签名原文第一行的服务名。
    #[must_use]
    pub fn service(&self) -> &str {
        &self.service
    }

    /// 生成签名头。
    ///
    /// `method` 会转大写（与 HTTP 请求行一致）；`request_uri` 必须与实际请求
    /// 的路径逐字节一致（含部署前缀，不含查询串——本客户端的端点都没有查询串）。
    /// `timestamp` 是秒级 Unix 时间戳，`nonce` 由调用方保证一次性。
    #[must_use]
    pub fn signed_headers(
        &self,
        method: &str,
        request_uri: &str,
        body: &[u8],
        timestamp: i64,
        nonce: &str,
    ) -> SignedHeaders {
        let method = method.to_uppercase();
        let service = &self.service;
        let body_hash = sha256_hex(body);
        let signing_input =
            format!("{service}\n{timestamp}\n{nonce}\n{method}\n{request_uri}\n{body_hash}");
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("HMAC 接受任意长度的 key");
        mac.update(signing_input.as_bytes());
        SignedHeaders {
            service: self.service.clone(),
            timestamp,
            nonce: nonce.to_owned(),
            signature: hex_lower(&mac.finalize().into_bytes()),
        }
    }
}

/// `sha256(body)` 的小写十六进制，供签名原文与调试使用。
#[must_use]
pub fn sha256_hex(body: &[u8]) -> String {
    hex_lower(&Sha256::digest(body))
}

/// 当前秒级 Unix 时间戳。
pub(crate) fn unix_timestamp() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return 0;
    };
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}

/// 一次性 nonce：UUIDv7 的 simple 形式（32 个十六进制字符，落在 8–128 内），
/// 带时间有序前缀与随机位，横向扩容的多个实例也不会撞。
pub(crate) fn fresh_nonce() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

/// 小写十六进制编码。
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        write!(out, "{byte:02x}").expect("写字符串不会失败");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 由 Console Go 实现 `auth.SignService` 生成的测试向量。
    ///
    /// 生成方式：Console 仓库 `apps/api/internal/auth/service.go`，固定
    /// `now = time.Unix(1_700_000_000, 123_456_789)`，nonce 为
    /// `strconv.FormatInt(now.UnixNano(), 36)` = `cwyvpeni7w9h`。
    const GO_TIMESTAMP: i64 = 1_700_000_000;
    const GO_NONCE: &str = "cwyvpeni7w9h";
    const GO_SECRET: &str = "test-secret";
    const GO_SERVICE: &str = "roostbot";

    #[test]
    fn matches_console_go_signservice_vectors() {
        let signer = ConsoleSigner::new(GO_SERVICE, GO_SECRET);
        let cases: [(&str, &str, &[u8], &str); 3] = [
            (
                "POST",
                "/console-api/api/auth/validate",
                br#"{"check_quota":"chat"}"#,
                "61d3276abb1951b7b6d0cf650cacc142ed813c18b5e32383bd876cb2acead29d",
            ),
            (
                "GET",
                "/console-api/api/auth/billing/leases/capability",
                b"",
                "eaf7819c8e02c3ee3a24f5022c318889e7e58c897901137e1c5ef445c5fad9f5",
            ),
            (
                "POST",
                "/console-api/api/auth/billing/leases/acquire",
                br#"{"user_id":"u","run_ref":"r"}"#,
                "e96286c356e841a318aa0a11eb5359e6041032f90e29c0782077d9913c6d96d9",
            ),
        ];
        for (method, uri, body, expected) in cases {
            let headers = signer.signed_headers(method, uri, body, GO_TIMESTAMP, GO_NONCE);
            assert_eq!(headers.signature, expected, "{method} {uri}");
            assert_eq!(headers.service, GO_SERVICE);
            assert_eq!(headers.timestamp, GO_TIMESTAMP);
            assert_eq!(headers.nonce, GO_NONCE);
        }
    }

    #[test]
    fn header_map_carries_the_four_signature_headers() {
        let signer = ConsoleSigner::new("roostbot", "secret");
        let headers = signer
            .signed_headers(
                "post",
                "/console-api/api/auth/validate",
                b"{}",
                1_700_000_000,
                "n1",
            )
            .into_header_map();
        assert_eq!(headers.get(SERVICE_HEADER).unwrap(), "roostbot");
        assert_eq!(headers.get(TIMESTAMP_HEADER).unwrap(), "1700000000");
        assert_eq!(headers.get(NONCE_HEADER).unwrap(), "n1");
        assert!(
            headers
                .get(SIGNATURE_HEADER)
                .unwrap()
                .to_str()
                .unwrap()
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    #[test]
    fn method_is_signed_uppercase() {
        let signer = ConsoleSigner::new("roostbot", "secret");
        let lower = signer.signed_headers("get", "/p", b"", 1, "n");
        let upper = signer.signed_headers("GET", "/p", b"", 1, "n");
        assert_eq!(lower.signature, upper.signature);
    }

    #[test]
    fn every_signing_component_changes_the_signature() {
        let signer = ConsoleSigner::new("roostbot", "secret");
        let base = signer.signed_headers("POST", "/p", b"{}", 1, "n");
        assert_ne!(
            base.signature,
            signer
                .signed_headers("POST", "/p", b"{} ", 1, "n")
                .signature
        );
        assert_ne!(
            base.signature,
            signer.signed_headers("POST", "/q", b"{}", 1, "n").signature
        );
        assert_ne!(
            base.signature,
            signer.signed_headers("POST", "/p", b"{}", 2, "n").signature
        );
        assert_ne!(
            base.signature,
            signer.signed_headers("POST", "/p", b"{}", 1, "m").signature
        );
        assert_ne!(
            base.signature,
            ConsoleSigner::new("roostbot", "other")
                .signed_headers("POST", "/p", b"{}", 1, "n")
                .signature
        );
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let signer = ConsoleSigner::new("roostbot", "super-secret-key");
        let debug = format!("{signer:?}");
        assert!(debug.contains("roostbot"));
        assert!(!debug.contains("super-secret-key"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn sha256_hex_matches_known_digest() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn fresh_nonce_is_sized_for_console() {
        let nonce = fresh_nonce();
        assert!((8..=128).contains(&nonce.len()), "{nonce}");
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(nonce, fresh_nonce());
    }
}

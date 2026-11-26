//! 短期下载链接的签名。**URL 里只有令牌，没有宿主路径。**
//!
//! 令牌 = `base64url(payload) + "." + HMAC-SHA256(base64url(payload))`，
//! payload 是 `v1\n<workspace_id>\n<exp_unix>\n<相对路径>`。签名密钥来自
//! [`crate::secrets::SecretBox::sign`]（v1 是进程随机密钥；接 KMS 时换实现即可）。
//!
//! 为什么不用数据库：下载链接是**派生数据**，5 分钟内有效，丢了重新签就行；
//! 不落库也就不需要清理任务。过期与篡改都在这里判，错误码由 HTTP 层映射
//! （见 `routes/files.rs` 的 `by-token`）。

use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::WorkspaceId;

use crate::secrets::SecretBox;

/// 默认有效期：5 分钟（契约上限）。
pub const DOWNLOAD_URL_TTL_SECS: u64 = 300;
/// 允许客户端请求的最长有效期。超过按上限截断（不放宽契约）。
pub const MAX_DOWNLOAD_URL_TTL_SECS: u64 = 300;

/// 令牌里的载荷。只在服务端解码，绝不出现在 URL 明文里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadClaims {
    pub workspace_id: WorkspaceId,
    /// 相对工作区根的路径（规范形态，不含 `..`）。
    pub path: String,
    /// Unix 秒。
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadUrlError {
    /// 过期（403 `url_expired`）。
    Expired,
    /// 签名不对 / 结构不合法（403 `url_invalid`）。
    Invalid,
}

/// 当前时间（Unix 秒）。
#[must_use]
pub fn now_unix() -> i64 {
    Utc::now().timestamp()
}

/// 把客户端请求的有效期截到 `[1, MAX]`：**只允许缩短**，不放宽契约上限。
#[must_use]
pub fn clamp_ttl(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DOWNLOAD_URL_TTL_SECS)
        .clamp(1, MAX_DOWNLOAD_URL_TTL_SECS)
}

/// 把 Unix 秒渲染成契约要求的 RFC 3339（UTC，毫秒）。
#[must_use]
pub fn rfc3339_of(expires_at: i64) -> String {
    DateTime::<Utc>::from_timestamp(expires_at, 0).map_or_else(
        || Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        |time| time.to_rfc3339_opts(SecondsFormat::Millis, true),
    )
}

/// 生成令牌。`expires_at` 是 Unix 秒；相对路径原样放进**签名载荷**。
#[must_use]
pub fn encode_token(
    secrets: &dyn SecretBox,
    workspace_id: WorkspaceId,
    path: &str,
    expires_at: i64,
) -> String {
    let payload = format!("v1\n{workspace_id}\n{expires_at}\n{path}");
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let mac = secrets.sign(&encoded);
    format!("{encoded}.{mac}")
}

/// 校验令牌：先验签（防篡改），再判过期，最后才解码路径。
///
/// **先验签再解码**：不让攻击者用畸形 base64 探测解析逻辑。
pub fn decode_token(
    secrets: &dyn SecretBox,
    token: &str,
) -> Result<DownloadClaims, DownloadUrlError> {
    let (encoded, mac) = token.split_once('.').ok_or(DownloadUrlError::Invalid)?;
    let expected = secrets.sign(encoded);
    if !constant_time_eq(mac.as_bytes(), expected.as_bytes()) {
        return Err(DownloadUrlError::Invalid);
    }

    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| DownloadUrlError::Invalid)?;
    let text = String::from_utf8(raw).map_err(|_| DownloadUrlError::Invalid)?;
    let mut parts = text.splitn(4, '\n');
    if parts.next() != Some("v1") {
        return Err(DownloadUrlError::Invalid);
    }
    let workspace_id: WorkspaceId = parts
        .next()
        .ok_or(DownloadUrlError::Invalid)?
        .parse()
        .map_err(|_| DownloadUrlError::Invalid)?;
    let expires_at: i64 = parts
        .next()
        .ok_or(DownloadUrlError::Invalid)?
        .parse()
        .map_err(|_| DownloadUrlError::Invalid)?;
    let path = parts.next().ok_or(DownloadUrlError::Invalid)?;
    if path.is_empty() || path.contains('\0') {
        return Err(DownloadUrlError::Invalid);
    }
    if expires_at <= now_unix() {
        return Err(DownloadUrlError::Expired);
    }

    Ok(DownloadClaims {
        workspace_id,
        path: path.to_owned(),
        expires_at,
    })
}

/// 常数时间比较，避免按字节提前返回泄露签名前缀。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::V1SecretBox;

    #[test]
    fn round_trip_keeps_workspace_and_relative_path() {
        let id = WorkspaceId::now();
        let token = encode_token(&V1SecretBox, id, "reports/a.md", now_unix() + 60);
        assert!(!token.contains('/'), "令牌必须 URL 安全: {token}");
        let claims = decode_token(&V1SecretBox, &token).expect("应能解出载荷");
        assert_eq!(claims.workspace_id, id);
        assert_eq!(claims.path, "reports/a.md");
    }

    #[test]
    fn tampered_mac_is_rejected() {
        let token = encode_token(&V1SecretBox, WorkspaceId::now(), "a.md", now_unix() + 60);
        let (payload, _) = token.split_once('.').expect("格式");
        assert_eq!(
            decode_token(&V1SecretBox, &format!("{payload}.deadbeef")),
            Err(DownloadUrlError::Invalid)
        );
        assert_eq!(
            decode_token(&V1SecretBox, "not-a-token"),
            Err(DownloadUrlError::Invalid)
        );
        assert_eq!(
            decode_token(&V1SecretBox, ""),
            Err(DownloadUrlError::Invalid)
        );
    }

    #[test]
    fn expired_token_reports_expired() {
        let token = encode_token(&V1SecretBox, WorkspaceId::now(), "a.md", now_unix() - 1);
        assert_eq!(
            decode_token(&V1SecretBox, &token),
            Err(DownloadUrlError::Expired)
        );
    }

    #[test]
    fn requested_ttl_is_clamped_to_five_minutes() {
        assert_eq!(clamp_ttl(None), DOWNLOAD_URL_TTL_SECS);
        assert_eq!(clamp_ttl(Some(0)), 1, "0 秒当 1 秒，不签立即过期的链接");
        assert_eq!(clamp_ttl(Some(10)), 10);
        assert_eq!(
            clamp_ttl(Some(86_400)),
            MAX_DOWNLOAD_URL_TTL_SECS,
            "请求一天也必须截到 5 分钟"
        );
        assert_eq!(MAX_DOWNLOAD_URL_TTL_SECS, 300, "契约上限是 5 分钟");
    }
}

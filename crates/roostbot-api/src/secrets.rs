//! API key 的封装边界。
//!
//! 契约（见 `docs/contracts/api-v1.md` §5.1）：
//! - 请求里的明文 key **只在这个模块里用一次**，封装完立刻丢弃；
//! - 响应只回 `fingerprint`，明文与密文都不回显；
//! - 任何 `Debug` / 日志 / 错误体都不得包含明文。
//!
//! # ⚠️ v1 的 [`V1SecretBox`] 不是加密
//!
//! `seal` 只做 **base64 编码 + `v0:` 前缀**。拿到数据库的人可以原样还原明文；
//! 它只是把"明文 key 直接入库"改成"不直接入库"的占位，给以后换 KMS / age /
//! libsodium 留一个 trait。**接 KMS 之前不得用于生产环境**。
//! 详见 [`V1SecretBox::seal`] 的注释。

use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use roostbot_core::hash::sha256_hex;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 指纹长度（hex 字符数）：SHA-256 前 8 字节 = 16 个 hex 字符。
const FINGERPRINT_PREFIX: &str = "sha256:";
const FINGERPRINT_HEX_LEN: usize = 16;

/// v1 占位封装的方案前缀。换成真正的加密时应当改成新前缀（例如 `v1:`），
/// 这样旧数据能被识别出来并重加密。
const V0_PREFIX: &str = "v0:";

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("密钥封装失败: {0}")]
    Seal(String),
    #[error("密钥解封失败: {0}")]
    Open(String),
}

/// 可替换的密钥封装器。
///
/// 对外只承载三件事：把明文变成可入库的字节（[`Self::seal`]）、计算一个
/// 不能还原明文的短指纹（[`Self::fingerprint`]）、以及**仅限需要把短命凭据
/// 重放给上游的流程**（OAuth device flow 的 `device_code`、Claude PKCE 的
/// verifier）把封装后的字节读回来（[`Self::open`]）。
///
/// `open` 不是给"回显凭据"用的：账号列表 / 状态接口永远只给 `account_ref`
/// 与 `status`，不调用它。
pub trait SecretBox: Send + Sync + std::fmt::Debug {
    /// 封装明文。**调用方在拿到结果后必须立刻丢弃明文。**
    fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError>;

    /// 回显用的指纹：SHA-256 前 8 字节 hex（16 字符）。
    fn fingerprint(&self, plaintext: &str) -> String;

    /// 解封 [`Self::seal`] 的输出。**只在必须重放给上游时调用。**
    fn open(&self, sealed: &[u8]) -> Result<String, SecretError>;

    /// 用实现内部的签名密钥对消息做 HMAC-SHA256，返回小写 hex。
    ///
    /// 用于 `files/download-url` 这类**不落库**的短期签名 URL（批次 1b）。
    /// v1 的默认实现用**进程内随机密钥**：链接有效期 ≤5 分钟，进程重启后
    /// 旧链接失效是可接受的；接 KMS 后由实现提供跨实例稳定的密钥
    /// （届时必须覆盖本方法）。
    fn sign(&self, message: &str) -> String {
        hmac_sha256_hex(process_signing_key(), message.as_bytes())
    }
}

/// v1 的占位实现。
///
/// **这不是加密。** `seal` 是 base64 + 前缀，可逆且不提供任何机密性；
/// 它的唯一作用是让"明文 key 不进数据库"这条边界在代码里有个名字，
/// 将来换成 KMS / age / libsodium 时只改这里。**接 KMS 前不得用于生产。**
#[derive(Debug, Default, Clone, Copy)]
pub struct V1SecretBox;

impl SecretBox for V1SecretBox {
    /// **不是加密，只是编码。**
    ///
    /// 输出 `v0:<base64(plaintext)>`。任何能读 `user_api_keys.ciphertext` 的人
    /// 都能还原明文；不得把它当机密存储。换成真正的加密后：
    /// 1. 改前缀为 `v1:`；
    /// 2. 迁移时按前缀重加密旧行；
    /// 3. 删掉这条注释与 `V0_PREFIX`。
    fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        Ok(format!("{V0_PREFIX}{}", base64_encode(plaintext.as_bytes())).into_bytes())
    }

    fn fingerprint(&self, plaintext: &str) -> String {
        // 带算法前缀：将来换 KMS 时指纹格式仍能自解释。
        let digest = sha256_hex(plaintext.as_bytes());
        format!("{FINGERPRINT_PREFIX}{}", &digest[..FINGERPRINT_HEX_LEN])
    }

    /// v1 的"解封"就是去前缀 + base64 解码；**同样不是解密**。
    fn open(&self, sealed: &[u8]) -> Result<String, SecretError> {
        let raw = std::str::from_utf8(sealed)
            .map_err(|err| SecretError::Open(format!("不是 UTF-8: {err}")))?;
        let encoded = raw
            .strip_prefix(V0_PREFIX)
            .ok_or_else(|| SecretError::Open("未知的方案前缀".to_owned()))?;
        let bytes = base64_decode(encoded)?;
        String::from_utf8(bytes).map_err(|err| SecretError::Open(format!("不是 UTF-8: {err}")))
    }
}

/// HMAC-SHA256（RFC 2104），返回小写 hex。
///
/// 短期下载链接的签名用它；`hmac` crate 已在依赖树里（OAuth 的 `state` 签名同源）。
#[must_use]
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(message);
    hex(&mac.finalize().into_bytes())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 进程级签名密钥。
///
/// 优先读 `/dev/urandom`；读不到（极少见）时用进程 id + 纳秒时间派生——
/// 仍然每个进程不同，只是熵低一些。签名 URL 不是长期凭据，这个强度足够。
fn process_signing_key() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut key = [0_u8; 32];
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            use std::io::Read as _;
            if file.read_exact(&mut key).is_ok() {
                return key;
            }
        }
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let seed = format!("{}:{nanos}", std::process::id());
        key.copy_from_slice(&Sha256::digest(seed.as_bytes()));
        key
    })
}

/// 标准 base64（含 `=` 补位）。
///
/// 手写而不是引依赖：只此一处、只用于 v1 占位；引入 `base64` crate 会让
/// "这不是加密"的占位实现看起来比它实际更重要。
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let bits = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((bits >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((bits >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((bits >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(bits & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 标准 base64 解码（只接受规范补位；v1 自己的输出一定是规范的）。
fn base64_decode(input: &str) -> Result<Vec<u8>, SecretError> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    if !input.len().is_multiple_of(4) {
        return Err(SecretError::Open("base64 长度不是 4 的倍数".to_owned()));
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    for chunk in input.as_bytes().chunks(4) {
        let mut bits: u32 = 0;
        let mut padding = 0usize;
        for (index, byte) in chunk.iter().enumerate() {
            let value = if *byte == b'=' {
                // `=` 只允许出现在末尾两位。
                if index < 2 {
                    return Err(SecretError::Open("base64 补位位置非法".to_owned()));
                }
                padding += 1;
                0
            } else {
                let position = ALPHABET
                    .iter()
                    .position(|candidate| candidate == byte)
                    .ok_or_else(|| SecretError::Open("base64 含非法字符".to_owned()))?;
                u8::try_from(position).map_err(|_| SecretError::Open("base64 越界".to_owned()))?
            };
            bits = (bits << 6) | u32::from(value);
        }
        out.push((bits >> 16) as u8);
        if padding < 2 {
            out.push((bits >> 8) as u8);
        }
        if padding < 1 {
            out.push(bits as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_round_trip() {
        let secrets = V1SecretBox;
        for plaintext in ["", "sk-test-secret", "device-code-123", "腾讯"] {
            let sealed = secrets.seal(plaintext).expect("封装");
            assert_eq!(secrets.open(&sealed).expect("解封"), plaintext);
        }
        assert!(secrets.open(b"plain").is_err());
        assert!(secrets.open(b"v0:not-base64!").is_err());
    }

    #[test]
    fn base64_matches_known_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "输入 {input:?}");
        }
    }

    #[test]
    fn hmac_matches_rfc4231_vector() {
        // RFC 4231 §4.2：key = 20 个 0x0b，data = "Hi There"。
        let digest = hmac_sha256_hex(&[0x0b; 20], b"Hi There");
        assert_eq!(
            digest,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn sign_is_deterministic_within_process_and_keyed() {
        let secrets = V1SecretBox;
        assert_eq!(secrets.sign("message"), secrets.sign("message"));
        assert_ne!(secrets.sign("message"), secrets.sign("message "));
        assert_eq!(
            secrets.sign("message").len(),
            64,
            "HMAC-SHA256 是 32 字节 hex"
        );
    }

    #[test]
    fn seal_is_prefixed_and_fingerprint_is_short_hex() {
        let secrets = V1SecretBox;
        let sealed = secrets.seal("sk-test-secret").expect("封装不会失败");
        let sealed = String::from_utf8(sealed).expect("v1 输出是 ASCII");
        assert!(sealed.starts_with(V0_PREFIX));
        assert!(!sealed.contains("sk-test-secret"), "库里的字节不该有明文");
        assert_eq!(sealed, "v0:c2stdGVzdC1zZWNyZXQ=");

        let fingerprint = secrets.fingerprint("sk-test-secret");
        assert_eq!(
            fingerprint.len(),
            FINGERPRINT_PREFIX.len() + FINGERPRINT_HEX_LEN
        );
        assert!(fingerprint.starts_with(FINGERPRINT_PREFIX));
        assert!(
            fingerprint[FINGERPRINT_PREFIX.len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit()),
            "前缀之后必须是 hex"
        );
        assert_eq!(
            fingerprint,
            secrets.fingerprint("sk-test-secret"),
            "同一明文指纹稳定"
        );
        assert_ne!(fingerprint, secrets.fingerprint("sk-test-secret2"));
    }
}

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

use roostbot_core::hash::sha256_hex;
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
}

/// 可替换的密钥封装器。
///
/// 只暴露两件事：把明文变成可入库的字节（[`Self::seal`]），以及计算一个
/// 不能还原明文的短指纹（[`Self::fingerprint`]）。
pub trait SecretBox: Send + Sync + std::fmt::Debug {
    /// 封装明文。**调用方在拿到结果后必须立刻丢弃明文。**
    fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError>;

    /// 回显用的指纹：SHA-256 前 8 字节 hex（16 字符）。
    fn fingerprint(&self, plaintext: &str) -> String;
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

#[cfg(test)]
mod tests {
    use super::*;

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

//! 密钥封装：只负责"封起来"和"算指纹"，**永远不负责还原**。
//!
//! 为什么 trait 没有 `open`：API 进程一旦具备还原明文的能力，"永不回显明文"就只能靠
//! 每个 handler 自觉。这里把能力从类型层面拿掉——写入之后，明文在整个服务里不可取回。
//! 需要明文的只有 runner（沙箱），它拿的是密钥引用，注入时由 KMS/密钥服务解密。
//!
//! ⚠️ 当前实现 [`Base64SecretBox`] **不是加密，v1 占位，接 KMS 前不得用于生产**。

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

/// 存储层看到的"密封后"形态。
pub trait SecretBox: Send + Sync + std::fmt::Debug {
    /// 把明文封装成待落库的密文。
    fn seal(&self, plaintext: &str) -> Vec<u8>;

    /// 稳定指纹：UI 展示与"是不是同一个 secret"的比对用，不能反推明文。
    fn fingerprint(&self, plaintext: &str) -> String;
}

/// **不是加密，v1 占位，接 KMS 前不得用于生产。**
///
/// 只是 base64：能读 `mcp_vault_secrets` 的人可以直接还原明文。选它是因为 5a 的验收点
/// 是"明文不出响应/Debug/引用"，而不是"数据库泄露后的机密性"——后者必须等 KMS。
/// 替换点只有这一个类型，调用方只依赖 [`SecretBox`]。
#[derive(Debug, Default, Clone, Copy)]
pub struct Base64SecretBox;

impl SecretBox for Base64SecretBox {
    fn seal(&self, plaintext: &str) -> Vec<u8> {
        STANDARD.encode(plaintext).into_bytes()
    }

    fn fingerprint(&self, plaintext: &str) -> String {
        let digest = Sha256::digest(plaintext.as_bytes());
        format!("sha256:{}", hex_prefix(&digest, 8))
    }
}

/// 取前 `count` 个字节的十六进制（默认 8 字节 = 16 个字符，够区分、不冗长）。
fn hex_prefix(bytes: &[u8], count: usize) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(count * 2);
    for byte in bytes.iter().take(count) {
        // 写入 String 不会失败；忽略返回的 Result 在 clippy 下需要显式处理。
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAINTEXT: &str = "ghp_super_secret_value";

    #[test]
    fn seal_is_not_reversible_through_the_trait_but_fingerprint_is_stable() {
        let secret_box = Base64SecretBox;
        let sealed = secret_box.seal(PLAINTEXT);
        // 占位实现下 base64 可以还原——这正是"不是加密"的含义，测试把它钉住。
        assert_eq!(
            String::from_utf8(STANDARD.decode(sealed).unwrap()).unwrap(),
            PLAINTEXT
        );
        assert_eq!(
            secret_box.fingerprint(PLAINTEXT),
            secret_box.fingerprint(PLAINTEXT)
        );
        assert_ne!(secret_box.fingerprint(PLAINTEXT), PLAINTEXT);
    }

    #[test]
    fn fingerprint_hides_plaintext_and_varies_by_value() {
        let secret_box = Base64SecretBox;
        let fingerprint = secret_box.fingerprint(PLAINTEXT);
        assert!(fingerprint.starts_with("sha256:"));
        assert_eq!(fingerprint.len(), "sha256:".len() + 16);
        assert!(!fingerprint.contains(PLAINTEXT));
        assert_ne!(
            fingerprint,
            secret_box.fingerprint("ghp_another_secret_value")
        );
    }

    #[test]
    fn debug_does_not_carry_inputs() {
        let debug = format!("{Base64SecretBox:?}");
        assert!(!debug.contains(PLAINTEXT));
    }
}

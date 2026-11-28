//! API key 的封装边界。
//!
//! 契约（见 `docs/contracts/api-v1.md` §5.1）：
//! - 请求里的明文 key **只在这个模块里用一次**，封装完立刻丢弃；
//! - 响应只回 `fingerprint`，明文与密文都不回显；
//! - 任何 `Debug` / 日志 / 错误体都不得包含明文。
//!
//! # [`V2SecretBox`]：AES-256-GCM（真实加密）
//!
//! 落库格式 `v1:<nonce_b64>:<ct_b64>`（12 字节随机 nonce，GCM tag 附在密文尾）。
//! 密钥来自 `ROOSTBOT_VAULT_KEY`（32 字节 base64）：
//!
//! - **prod / staging 未配置 → 启动失败**（[`V2SecretBox::from_env`] 返回错误，入口直接退出）；
//! - **dev 未配置 → 固定的 dev 密钥 + WARN**。dev 密钥是**公开常量**，只用于
//!   本机开发；它让"本地不配环境变量也能跑"，**绝不允许**出现在生产环境。
//!
//! 旧 [`V1SecretBox`] 的 `v0:` 值是 base64 占位（不是加密）。[`V2SecretBox::open`]
//! 仍然读得懂它（迁移期的旧行），但**写入永远产出 `v1:`**：下一次更新 / 新建就
//! 完成惰性升级，读路径不会为了升级而写库。
//!
//! 换 KMS 时只改这一个文件：`SecretBox` 是 trait，调用方只认 trait。

use std::sync::OnceLock;

use hmac::{Hmac, KeyInit, Mac};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use roostbot_core::Env;
use roostbot_core::hash::sha256_hex;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 指纹长度（hex 字符数）：SHA-256 前 8 字节 = 16 个 hex 字符。
const FINGERPRINT_PREFIX: &str = "sha256:";
const FINGERPRINT_HEX_LEN: usize = 16;

/// v1 占位封装的方案前缀。V2 保留它**只用于读取**旧行。
const V0_PREFIX: &str = "v0:";

/// V2（AES-256-GCM）的方案前缀。
const V1_PREFIX: &str = "v1:";

/// 密钥环境变量：32 字节的 base64（标准字母表，含 `=` 补位）。
pub const VAULT_KEY_ENV: &str = "ROOSTBOT_VAULT_KEY";

/// AES-256 密钥长度。
const KEY_LEN: usize = 32;
/// GCM nonce 长度（ring 只接受 96 位 nonce 走快路径）。
const NONCE_LEN: usize = 12;

#[derive(Debug, Error)]
pub enum SecretError {
    #[error("密钥封装失败: {0}")]
    Seal(String),
    #[error("密钥解封失败: {0}")]
    Open(String),
    /// 密钥配置错误（缺失 / 不是 32 字节 base64）。prod 下就是启动失败。
    #[error("vault 密钥配置错误: {0}")]
    Key(String),
}

/// 可替换的密钥封装器。
///
/// 对外只承载三件事：把明文变成可入库的字节（[`Self::seal`]）、计算一个
/// 不能还原明文的短指纹（[`Self::fingerprint`]）、以及**仅限需要把短命凭据
/// 重放给上游的流程**（OAuth device flow 的 `device_code`、Claude PKCE 的
/// verifier、沙箱 vault 发布）把封装后的字节读回来（[`Self::open`]）。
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
    /// 默认实现用**进程内随机密钥**：链接有效期 ≤5 分钟，进程重启后旧链接
    /// 失效是可接受的；接 KMS 后由实现提供跨实例稳定的密钥（届时必须覆盖）。
    fn sign(&self, message: &str) -> String {
        hmac_sha256_hex(process_signing_key(), message.as_bytes())
    }
}

/// AES-256-GCM 实现（v1）。
///
/// 每次 `seal` 用系统随机源生成 12 字节 nonce；GCM 的认证标签附在密文尾，
/// 因此错误密钥 / 被篡改的密文会在 `open` 时**认证失败**，而不是返回垃圾明文。
///
/// `Debug` 手写：密钥一个字都不进日志。
#[derive(Clone)]
pub struct V2SecretBox {
    key: std::sync::Arc<LessSafeKey>,
}

impl std::fmt::Debug for V2SecretBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("V2SecretBox")
            .field("key", &"<redacted 32-byte AES-256-GCM key>")
            .finish()
    }
}

impl V2SecretBox {
    /// 从**原始 32 字节**构造（测试 / KMS 适配层用）。
    #[must_use]
    pub fn from_key(key: [u8; KEY_LEN]) -> Self {
        let unbound = UnboundKey::new(&AES_256_GCM, &key).expect("AES-256-GCM 接受 32 字节密钥");
        Self {
            key: std::sync::Arc::new(LessSafeKey::new(unbound)),
        }
    }

    /// 从 base64 密钥构造。长度不是 32 字节 → [`SecretError::Key`]。
    pub fn from_base64(encoded: &str) -> Result<Self, SecretError> {
        let bytes = base64_decode(encoded.trim())
            .map_err(|_| SecretError::Key(format!("{VAULT_KEY_ENV} 不是合法 base64")))?;
        let key: [u8; KEY_LEN] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            SecretError::Key(format!(
                "{VAULT_KEY_ENV} 必须是 {KEY_LEN} 字节的 base64（实际 {} 字节）",
                bytes.len()
            ))
        })?;
        Ok(Self::from_key(key))
    }

    /// **进程环境**里的密钥策略。
    ///
    /// - prod / staging：必须配置 `ROOSTBOT_VAULT_KEY`，否则启动失败；
    /// - dev：缺失时用固定 dev 密钥 + WARN（**dev only**，常量是公开的）。
    ///
    /// [`Self::from_value`] 把"读环境变量"与"策略"分开，测试可以确定地覆盖三种
    /// 情况，不受进程环境干扰。
    pub fn from_env(env: Env) -> Result<Self, SecretError> {
        let raw = std::env::var(VAULT_KEY_ENV).ok();
        Self::from_value(env, raw.as_deref())
    }

    /// 与 [`Self::from_env`] 相同的策略，但密钥由调用方给出（测试 / 配置注入）。
    pub fn from_value(env: Env, raw: Option<&str>) -> Result<Self, SecretError> {
        match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
            Some(encoded) => Self::from_base64(encoded),
            None if env.is_dev() => {
                // 固定常量：谁都能算出来，所以**只**能在 dev 用。
                tracing::warn!(
                    %VAULT_KEY_ENV,
                    "未配置 vault 密钥：使用固定的 dev 密钥（DEV ONLY，不得用于生产）"
                );
                Ok(Self::from_key(dev_key()))
            }
            None => Err(SecretError::Key(format!(
                "{VAULT_KEY_ENV} 未配置：非 dev 环境必须提供 32 字节 base64 密钥"
            ))),
        }
    }
}

impl SecretBox for V2SecretBox {
    fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        let mut nonce_bytes = [0_u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce_bytes)
            .map_err(|_| SecretError::Seal("系统随机源不可用".to_owned()))?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut ciphertext = plaintext.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut ciphertext)
            .map_err(|_| SecretError::Seal("AES-256-GCM 加密失败".to_owned()))?;
        Ok(format!(
            "{V1_PREFIX}{}:{}",
            base64_encode(&nonce_bytes),
            base64_encode(&ciphertext)
        )
        .into_bytes())
    }

    fn fingerprint(&self, plaintext: &str) -> String {
        fingerprint_of(plaintext)
    }

    fn open(&self, sealed: &[u8]) -> Result<String, SecretError> {
        let raw = std::str::from_utf8(sealed)
            .map_err(|err| SecretError::Open(format!("不是 UTF-8: {err}")))?;
        // 旧 v0（base64 占位）在迁移期仍要能读；读路径**不**写库，下一次写
        // 走 seal() 自然升级成 v1。
        if raw.starts_with(V0_PREFIX) {
            return V1SecretBox.open(sealed);
        }
        let rest = raw
            .strip_prefix(V1_PREFIX)
            .ok_or_else(|| SecretError::Open("未知的方案前缀".to_owned()))?;
        let (nonce_b64, ciphertext_b64) = rest
            .split_once(':')
            .ok_or_else(|| SecretError::Open("v1 密文缺 nonce 分隔符".to_owned()))?;
        let nonce_bytes = base64_decode(nonce_b64)?;
        let nonce_array: [u8; NONCE_LEN] = nonce_bytes
            .try_into()
            .map_err(|_| SecretError::Open(format!("nonce 必须是 {NONCE_LEN} 字节的 base64")))?;
        let mut ciphertext = base64_decode(ciphertext_b64)?;
        let nonce = Nonce::assume_unique_for_key(nonce_array);
        let plaintext = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut ciphertext)
            .map_err(|_| SecretError::Open("认证失败：密钥不对或密文被篡改".to_owned()))?;
        String::from_utf8(plaintext.to_vec())
            .map_err(|err| SecretError::Open(format!("不是 UTF-8: {err}")))
    }
}

/// dev 专用固定密钥：`sha256("roostbot-dev-vault-key (dev only)")`。
///
/// 它是**公开可推导**的，只为了让本地开发不需要配环境变量；生产用
/// `ROOSTBOT_VAULT_KEY`。
fn dev_key() -> [u8; KEY_LEN] {
    let digest = Sha256::digest(b"roostbot-dev-vault-key (dev only)");
    let mut key = [0_u8; KEY_LEN];
    key.copy_from_slice(&digest[..KEY_LEN]);
    key
}

fn fingerprint_of(plaintext: &str) -> String {
    // 带算法前缀：将来换 KMS 时指纹格式仍能自解释。
    let digest = sha256_hex(plaintext.as_bytes());
    format!("{FINGERPRINT_PREFIX}{}", &digest[..FINGERPRINT_HEX_LEN])
}

/// v1 的 base64 占位实现。
///
/// **这不是加密。** `seal` 是 base64 + 前缀，可逆且不提供任何机密性。
/// 保留它有两个用途：
/// 1. [`V2SecretBox::open`] 用它读迁移期的 `v0:` 行；
/// 2. `signing.rs` 的签名单位测试仍用它做确定性实现。
///
/// 新写入**不再**走这里（[`V2SecretBox::seal`] 产出 `v1:`）。
#[derive(Debug, Default, Clone, Copy)]
pub struct V1SecretBox;

impl SecretBox for V1SecretBox {
    /// **不是加密，只是编码。** 输出 `v0:<base64(plaintext)>`。
    fn seal(&self, plaintext: &str) -> Result<Vec<u8>, SecretError> {
        Ok(format!("{V0_PREFIX}{}", base64_encode(plaintext.as_bytes())).into_bytes())
    }

    fn fingerprint(&self, plaintext: &str) -> String {
        fingerprint_of(plaintext)
    }

    /// v0 的"解封"就是去前缀 + base64 解码；**同样不是解密**。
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
/// 手写而不是引依赖：只用于 v0/v1 的载荷编码，字节量极小；引入 `base64` crate
/// 会让"v0 不是加密"的事实看起来比它更重要。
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

    fn dev_box() -> V2SecretBox {
        V2SecretBox::from_key([7_u8; KEY_LEN])
    }

    /// 1) AES-256-GCM 往返；同一明文两次密文不同（nonce 随机）。
    #[test]
    fn v2_seal_and_open_round_trip() {
        let secrets = dev_box();
        for plaintext in ["", "sk-test-secret", "腾讯", &"x".repeat(4096)] {
            let sealed = secrets.seal(plaintext).expect("封装");
            let text = String::from_utf8(sealed.clone()).expect("v1 输出是 ASCII");
            assert!(text.starts_with(V1_PREFIX), "{text}");
            assert!(!text.contains(plaintext) || plaintext.is_empty());
            assert_eq!(secrets.open(&sealed).expect("解封"), plaintext);
        }
        let first = secrets.seal("same").unwrap();
        let second = secrets.seal("same").unwrap();
        assert_ne!(first, second, "nonce 必须每次随机");
    }

    /// 2) 错误密钥 → GCM 认证失败（不是"解出乱码"）。
    #[test]
    fn v2_wrong_key_fails_authentication() {
        let alice = V2SecretBox::from_key([1_u8; KEY_LEN]);
        let bob = V2SecretBox::from_key([2_u8; KEY_LEN]);
        let sealed = alice.seal("top-secret").expect("封装");
        assert!(bob.open(&sealed).is_err(), "另一把密钥不能解开");
        // 篡改密文（改最后一个 base64 字符）也必须认证失败。
        let mut text = String::from_utf8(sealed).unwrap();
        let last = text.pop().unwrap();
        text.push(if last == 'A' { 'B' } else { 'A' });
        assert!(alice.open(text.as_bytes()).is_err(), "篡改必须被认证拒绝");
        assert!(alice.open(b"v1:not-a-nonce:AAAA").is_err());
        assert!(alice.open(b"plain").is_err());
        assert!(alice.open(b"v0:not-base64!").is_err());
    }

    /// 3) 旧 `v0:` 能读；下一次写入是 `v1:`（读路径不写库）。
    #[test]
    fn v2_reads_legacy_v0_and_next_write_is_v1() {
        let legacy = V1SecretBox.seal("legacy-value").expect("v0 编码");
        assert!(legacy.starts_with(V0_PREFIX.as_bytes()));

        let secrets = dev_box();
        assert_eq!(secrets.open(&legacy).expect("旧值必须可读"), "legacy-value");

        // 触发一次"写入"（与路由 / 存储的写路径同形）：产出 v1。
        let upgraded = secrets.seal("legacy-value").expect("封装");
        assert!(upgraded.starts_with(V1_PREFIX.as_bytes()));
        assert_eq!(secrets.open(&upgraded).unwrap(), "legacy-value");
    }

    /// 4) 密钥策略：prod 缺失 → 错误；dev 缺失 → 固定 dev key + WARN。
    #[test]
    fn key_policy_requires_key_outside_dev() {
        let encoded = base64_encode(&[3_u8; KEY_LEN]);
        assert!(V2SecretBox::from_value(Env::Prod, None).is_err());
        assert!(V2SecretBox::from_value(Env::Staging, None).is_err());
        assert!(
            V2SecretBox::from_value(Env::Prod, Some(&encoded)).is_ok(),
            "配了 32 字节 base64 就必须能启动"
        );

        // dev 缺失 → 可用，且密钥是固定常量（两次构造能互相解开）。
        let first = V2SecretBox::from_value(Env::Dev, None).expect("dev 必须有回退");
        let second = V2SecretBox::from_value(Env::Dev, None).expect("dev 必须有回退");
        let sealed = first.seal("dev-secret").unwrap();
        assert_eq!(second.open(&sealed).unwrap(), "dev-secret");

        // 长度 / 编码不对：任何环境都失败（不回退到 dev key）。
        assert!(V2SecretBox::from_value(Env::Dev, Some("not-base64!")).is_err());
        let short = base64_encode(&[1_u8; 16]);
        assert!(V2SecretBox::from_value(Env::Dev, Some(&short)).is_err());
        assert!(V2SecretBox::from_value(Env::Prod, Some("  ")).is_err());
    }

    /// 5) 指纹语义不变：sha256: + 16 hex，稳定且随明文变化。
    #[test]
    fn fingerprint_stays_sha256_prefixed() {
        let secrets = dev_box();
        let fingerprint = secrets.fingerprint("sk-test-secret");
        assert_eq!(
            fingerprint.len(),
            FINGERPRINT_PREFIX.len() + FINGERPRINT_HEX_LEN
        );
        assert!(fingerprint.starts_with(FINGERPRINT_PREFIX));
        assert!(
            fingerprint[FINGERPRINT_PREFIX.len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
        assert_eq!(fingerprint, secrets.fingerprint("sk-test-secret"));
        assert_ne!(fingerprint, secrets.fingerprint("sk-test-secret2"));
        // V1 与 V2 的指纹必须一致：升级加密不改变"同一个值的身份"。
        assert_eq!(fingerprint, V1SecretBox.fingerprint("sk-test-secret"));
    }

    /// 6) base64 已知向量 + `Debug` 不泄漏密钥。
    #[test]
    fn base64_vectors_and_debug_redaction() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "输入 {input:?}");
        }
        let debug = format!("{:?}", dev_box());
        assert!(!debug.contains("07070707"), "{debug}");
        assert!(debug.contains("redacted"));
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
        let secrets = V2SecretBox::from_key([7_u8; KEY_LEN]);
        assert_eq!(secrets.sign("message"), secrets.sign("message"));
        assert_ne!(secrets.sign("message"), secrets.sign("message "));
        assert_eq!(secrets.sign("message").len(), 64);
    }
}

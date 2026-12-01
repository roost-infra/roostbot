//! 密钥封装与 vault 文件：**decrypt 只发生在网关进程**（ADR 0023）。
//!
//! 这个 crate 把两件曾经长在 `roostbot-api` 里的事挪到共享位置，好让
//! `roostbot-gateway` 成为唯一的解密者，而 api / worker 只经内部 API 取 grant：
//!
//! 1. [`secrets`]：`SecretBox`（AES-256-GCM `v1:` 封装）与指纹。api 仍需要它
//!    **封装**用户自己填进来的 key（封装与解密是两个方向，只有解密搬去了网关）。
//! 2. [`publish`]：按引用发布本回合的 vault 文件（快照 → 只解被引用的名字 →
//!    0600 落盘 → 指纹收敛）。
//!
//! [`file`] 只有落盘与删除的机械动作（无密钥、无解密），任何进程都能用：
//! api 在 run 结束时删文件，网关在起回合时写文件。

pub mod file;
pub mod publish;
pub mod secrets;

pub use file::{VAULT_FILE_NAME, remove_vault_file, run_dir, write_vault_file};
pub use publish::{
    ResolvedVault, SETTLE_ATTEMPTS, VaultError, VaultSnapshotSource, collect_server_refs,
    collect_vault_refs, missing_refs, publish_vault, referenced_plaintexts, resolve_vault,
};
pub use secrets::{
    SecretBox, SecretError, V1SecretBox, V2SecretBox, VAULT_KEY_ENV, hmac_sha256_hex,
};

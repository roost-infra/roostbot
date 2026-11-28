//! 密钥封装：实现已搬到 `roostbot-vault`（ADR 0023）。
//!
//! 方向没有变：api 仍要**封装**用户自己填进来的 key（`seal`），也仍有 OAuth
//! device flow 这类"读回短期凭据"的 `open` 调用点。变的是**沙箱 vault 的
//! 签发与解密**——那一步搬进了网关，api 只消费网关返回的签发结果。
//!
//! 保留这个模块是为了既有路径（`crate::secrets::SecretBox`）不出现两套实现：
//! 这里只做 re-export，默认名单 / 密钥策略 / 指纹口径都以 crate 为准。

pub use roostbot_vault::secrets::{
    SecretBox, SecretError, V1SecretBox, V2SecretBox, VAULT_KEY_ENV,
};

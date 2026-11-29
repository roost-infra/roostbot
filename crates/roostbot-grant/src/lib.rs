//! 短时 grant：**网关签发，其余进程只认声明**（ADR 0023）。
//!
//! 一个 grant 是"这一回合 / 这台电脑能做什么"的快照：身份、工具 allow / deny、
//! 守卫工具、沙箱策略引用、egress，以及 vault 指纹。它**不是**用户 JWT：
//! 有效期按分钟计（[`DEFAULT_TTL_SECS`]），只在内网服务之间流转。
//!
//! # 为什么是自包含令牌而不是一张表
//!
//! 校验发生在数据面（今天的 api，将来的 runner），校验方不连网关、也不查库：
//! 签名 + `exp` 就能回答"这张 grant 是不是网关发的、过期没有"。所以
//! `grants` 没有需要单写者的行，网关重启也不会让在飞的回合立刻失效。
//!
//! 明文**不在令牌里**：vault 的 `name -> value` 只出现在签发响应
//! （[`VaultIssue::secrets`]）里，由 api 写进 0600 文件；令牌只带指纹与名字。
//!
//! # 密钥
//!
//! `ROOSTBOT_GRANT_KEY`（32 字节 base64）。非 dev 环境缺失 → [`GrantSigner::from_env`]
//! 返回错误（网关启动失败）；dev 用公开常量 + WARN，与 vault 密钥同一套策略。

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use roostbot_core::Env;
use roostbot_policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 签名密钥的环境变量名（32 字节 base64）。
pub const GRANT_KEY_ENV: &str = "ROOSTBOT_GRANT_KEY";

/// 令牌里的签发者标识（校验方只确认它，不参与信任决策）。
pub const GRANT_ISSUER: &str = "roostbot-gateway";

/// 默认有效期：5 分钟。回合的授权窗口按分钟计，不签发长期凭据。
pub const DEFAULT_TTL_SECS: i64 = 300;

const KEY_LEN: usize = 32;

#[derive(Debug, Error)]
pub enum GrantError {
    /// 密钥配置错误（缺失 / 不是 32 字节 base64）。非 dev 下就是启动失败。
    #[error("grant 签名密钥配置错误: {0}")]
    Key(String),
    /// 令牌结构不对（缺分隔符 / base64 非法 / JSON 不合法）。
    #[error("grant 令牌格式非法: {0}")]
    Malformed(String),
    /// 签名对不上（被篡改或不是本密钥签发）。
    #[error("grant 签名不匹配")]
    Signature,
    /// 过期。`exp` 与校验时钟都用 Unix 秒。
    #[error("grant 已过期（exp={exp}, now={now}）")]
    Expired { exp: i64, now: i64 },
}

/// 一条签名密钥。网关持有它签发；测试 / 将来的校验方可以只做 [`Self::verify`]。
#[derive(Clone)]
pub struct GrantSigner {
    key: [u8; KEY_LEN],
}

impl std::fmt::Debug for GrantSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrantSigner")
            .field("key", &"<redacted 32-byte HMAC key>")
            .finish()
    }
}

impl GrantSigner {
    /// 从原始 32 字节构造（网关启动时从配置读、测试直接给）。
    #[must_use]
    pub const fn from_key(key: [u8; KEY_LEN]) -> Self {
        Self { key }
    }

    /// 从 base64 密钥构造。长度不是 32 字节 → [`GrantError::Key`]。
    ///
    /// # Errors
    /// base64 非法或长度不是 32 字节。
    pub fn from_base64(encoded: &str) -> Result<Self, GrantError> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|_| GrantError::Key(format!("{GRANT_KEY_ENV} 不是合法 base64")))?;
        let key: [u8; KEY_LEN] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            GrantError::Key(format!(
                "{GRANT_KEY_ENV} 必须是 {KEY_LEN} 字节的 base64（实际 {} 字节）",
                bytes.len()
            ))
        })?;
        Ok(Self::from_key(key))
    }

    /// 进程环境里的密钥策略（与 vault 密钥同形：非 dev 缺失 = 启动失败）。
    ///
    /// # Errors
    /// 非 dev 环境缺失或取值非法。
    pub fn from_env(env: Env) -> Result<Self, GrantError> {
        let raw = std::env::var(GRANT_KEY_ENV).ok();
        Self::from_value(env, raw.as_deref())
    }

    /// 与 [`Self::from_env`] 相同，但密钥由调用方给出（测试 / 配置注入）。
    ///
    /// # Errors
    /// 非 dev 环境缺失或取值非法。
    pub fn from_value(env: Env, raw: Option<&str>) -> Result<Self, GrantError> {
        match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
            Some(encoded) => Self::from_base64(encoded),
            None if env.is_dev() => {
                tracing::warn!(
                    %GRANT_KEY_ENV,
                    "未配置 grant 签名密钥：使用固定的 dev 密钥（DEV ONLY，不得用于生产）"
                );
                Ok(Self::from_key(dev_key()))
            }
            None => Err(GrantError::Key(format!(
                "{GRANT_KEY_ENV} 未配置：非 dev 环境必须提供 32 字节 base64 密钥"
            ))),
        }
    }

    /// 签发：`base64url(payload).base64url(hmac)`。
    ///
    /// # Errors
    /// claims 序列化失败（实践中只有不可序列化的类型才会出现）。
    pub fn issue(&self, claims: &GrantClaims) -> Result<String, GrantError> {
        let payload = serde_json::to_vec(claims)
            .map_err(|err| GrantError::Malformed(format!("claims 序列化失败: {err}")))?;
        let encoded = URL_SAFE_NO_PAD.encode(&payload);
        let signature = self.signature(encoded.as_bytes());
        Ok(format!("{encoded}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    /// 校验签名与 `exp`。`now` 由调用方给（Unix 秒），测试可以确定地造过期。
    ///
    /// # Errors
    /// 结构非法 / 签名不匹配 / 已过期。
    pub fn verify(&self, token: &str, now: i64) -> Result<GrantClaims, GrantError> {
        let (encoded, signature) = token
            .split_once('.')
            .ok_or_else(|| GrantError::Malformed("缺签名分隔符".to_owned()))?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| GrantError::Malformed("签名不是合法 base64url".to_owned()))?;
        if !constant_time_eq(&signature, &self.signature(encoded.as_bytes())) {
            return Err(GrantError::Signature);
        }
        let payload = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| GrantError::Malformed("载荷不是合法 base64url".to_owned()))?;
        let claims: GrantClaims = serde_json::from_slice(&payload)
            .map_err(|err| GrantError::Malformed(format!("载荷不是合法 claims: {err}")))?;
        if claims.exp <= now {
            return Err(GrantError::Expired {
                exp: claims.exp,
                now,
            });
        }
        Ok(claims)
    }

    fn signature(&self, message: &[u8]) -> Vec<u8> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC 接受任意长度密钥");
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }
}

/// 定长比较：不因为第一个不同字节的位置而提前返回。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

/// dev 专用固定密钥：`sha256("roostbot-dev-grant-key (dev only)")`。
///
/// 与 vault 的 dev 密钥同理：公开可推导，只为了让本机开发不配环境变量。
fn dev_key() -> [u8; KEY_LEN] {
    let digest = Sha256::digest(b"roostbot-dev-grant-key (dev only)");
    let mut key = [0_u8; KEY_LEN];
    key.copy_from_slice(&digest[..KEY_LEN]);
    key
}

// ---------------------------------------------------------------- 请求 / 响应

/// api（或 worker 的 `start_turn`）向网关要一张 grant。
///
/// `run_id` 与 `computer_id` **恰好给一个**：回合授权与电脑授权是两张不同的票。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRequest {
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_id: Option<String>,
    /// 这一回合以谁的身份跑（`None` = 没有 bot 的 legacy 回合）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

impl GrantRequest {
    /// 授权对象：回合或电脑。两者都给 / 都不给 → `None`（调用方拒绝）。
    #[must_use]
    pub fn subject(&self) -> Option<GrantSubject> {
        match (&self.run_id, &self.computer_id) {
            (Some(run_id), None) => Some(GrantSubject::Run {
                run_id: run_id.clone(),
            }),
            (None, Some(computer_id)) => Some(GrantSubject::Computer {
                computer_id: computer_id.clone(),
            }),
            _ => None,
        }
    }
}

/// 授权的对象。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GrantSubject {
    Run { run_id: String },
    Computer { computer_id: String },
}

/// bot 身份（grant 里只放标识，不放 persona 正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotIdentity {
    pub bot_id: String,
    pub name: String,
    pub role: String,
}

/// 工具权限快照：`deny` 永远压过 `allow`；`guarded` 是要审批的集合。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPermissions {
    /// 白名单；空 = 全集（与 `bots.tools_allow` 同语义）。
    #[serde(default)]
    pub allow: Vec<String>,
    /// 黑名单；非空时这些名字一律不注册。
    #[serde(default)]
    pub deny: Vec<String>,
    /// 需要人工审批的工具（部署守卫面 ∪ bot 审批档推导）。
    #[serde(default)]
    pub guarded: Vec<String>,
    /// `ask` / `edits` / `auto` / `full`（`bots.approval`）。
    pub approval: String,
}

/// 沙箱策略快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxClaim {
    /// 工作区访问档（`read_only` / `workspace_write` / `full`）。
    pub workspace_access: String,
    /// 沙箱侧引用的策略名（`workspace:<access>`），执行面按它取实现。
    pub policy_ref: String,
    /// 完整策略（可序列化的 [`SandboxPolicy`]）。
    pub policy: SandboxPolicy,
    /// 可写根（`policy` 里已含；单独列出方便沙箱直接挂载）。
    #[serde(default)]
    pub writable_roots: Vec<String>,
}

/// 出站访问快照。v1 只带配置的允许 / 拒绝主机，不实现代理本身。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressClaim {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// grant 里的 vault 声明：**指纹 + 名字，没有值**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultClaim {
    pub status: VaultStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub missing: Vec<String>,
}

/// vault 签发的三种结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultStatus {
    /// 有引用、全部解出并写进了响应。
    Ready,
    /// 没有引用（本回合不需要任何密钥）。
    Empty,
    /// 读库 / 解密失败。**不阻断回合**：受影响的只是 MCP 凭据。
    Unavailable,
}

/// 签名后的 grant 声明。字段就是"这一回合能做什么"的全部。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantClaims {
    pub iss: String,
    /// 签发时间（Unix 秒）。
    pub iat: i64,
    /// 过期时间（Unix 秒）。
    pub exp: i64,
    /// 令牌 id（日志 / 将来吊销用）。
    pub jti: String,
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub subject: GrantSubject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<BotIdentity>,
    pub tools: ToolPermissions,
    pub sandbox: SandboxClaim,
    #[serde(default)]
    pub egress: EgressClaim,
    pub vault: VaultClaim,
}

/// 签发响应：令牌 + 同一份声明（方便调用方直接用，不必再解一遍） + vault 明文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantResponse {
    pub token: String,
    pub claims: GrantClaims,
    pub vault: VaultIssue,
}

/// vault 签发结果（**唯一带明文的结构**）。
///
/// `Debug` 手写：任何日志 / panic 信息都不能带出 `secrets` 的值。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultIssue {
    pub status: VaultStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub missing: Vec<String>,
    /// 名字 → 明文。只为**本回合实际引用**的名字签发；没有引用时为空。
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
}

impl std::fmt::Debug for VaultIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultIssue")
            .field("status", &self.status)
            .field("fingerprint", &self.fingerprint)
            .field("refs", &self.refs)
            .field("missing", &self.missing)
            .field(
                "secrets",
                &format!("<redacted {} secret(s)>", self.secrets.len()),
            )
            .finish()
    }
}

/// `POST /internal/v1/grants/introspect` 的请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntrospectRequest {
    pub token: String,
}

/// introspect 的响应：`active=false` 时 `reason` 是机器可读的短码。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntrospectResponse {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claims: Option<GrantClaims>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; KEY_LEN] = [7_u8; KEY_LEN];

    fn claims(exp: i64) -> GrantClaims {
        GrantClaims {
            iss: GRANT_ISSUER.to_owned(),
            iat: exp - DEFAULT_TTL_SECS,
            exp,
            jti: uuid::Uuid::now_v7().to_string(),
            user_id: "user-a".to_owned(),
            workspace_id: Some(uuid::Uuid::now_v7().to_string()),
            subject: GrantSubject::Run {
                run_id: uuid::Uuid::now_v7().to_string(),
            },
            identity: Some(BotIdentity {
                bot_id: uuid::Uuid::now_v7().to_string(),
                name: "analyst".to_owned(),
                role: "analyst".to_owned(),
            }),
            tools: ToolPermissions {
                allow: vec!["read_file".to_owned()],
                deny: vec!["publish_artifact".to_owned()],
                guarded: vec!["publish_artifact".to_owned()],
                approval: "ask".to_owned(),
            },
            sandbox: SandboxClaim {
                workspace_access: "workspace_write".to_owned(),
                policy_ref: "workspace:workspace_write".to_owned(),
                policy: SandboxPolicy::WorkspaceWrite {
                    writable_roots: vec!["/data/ws".to_owned()],
                    network_access: false,
                    excluded: Vec::new(),
                },
                writable_roots: vec!["/data/ws".to_owned()],
            },
            egress: EgressClaim::default(),
            vault: VaultClaim {
                status: VaultStatus::Empty,
                fingerprint: None,
                refs: Vec::new(),
                missing: Vec::new(),
            },
        }
    }

    /// 1) 往返：签名 → 校验拿到同一份声明。
    #[test]
    fn issue_and_verify_round_trip() {
        let signer = GrantSigner::from_key(KEY);
        let claims = claims(1_000);
        let token = signer.issue(&claims).expect("签发");
        assert_eq!(signer.verify(&token, 999).expect("校验"), claims);
    }

    /// 2) 过期按秒拒绝（`exp <= now`）。
    #[test]
    fn expired_grant_is_rejected() {
        let signer = GrantSigner::from_key(KEY);
        let token = signer.issue(&claims(1_000)).expect("签发");
        assert!(matches!(
            signer.verify(&token, 1_000),
            Err(GrantError::Expired { .. })
        ));
        assert!(matches!(
            signer.verify(&token, 2_000),
            Err(GrantError::Expired { .. })
        ));
    }

    /// 3) 篡改载荷 / 换密钥 / 结构非法都被拒。
    #[test]
    fn tampered_tokens_are_rejected() {
        let signer = GrantSigner::from_key(KEY);
        let token = signer.issue(&claims(1_000)).expect("签发");
        let (payload, signature) = token.split_once('.').unwrap();
        let mut forged = claims(9_999);
        forged.user_id = "user-b".to_owned();
        let forged_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert!(matches!(
            signer.verify(&format!("{forged_payload}.{signature}"), 0),
            Err(GrantError::Signature)
        ));
        assert!(matches!(
            GrantSigner::from_key([8_u8; KEY_LEN]).verify(&token, 0),
            Err(GrantError::Signature)
        ));
        assert!(matches!(
            signer.verify("no-dot", 0),
            Err(GrantError::Malformed(_))
        ));
        assert!(matches!(
            signer.verify(&format!("{payload}.!!!"), 0),
            Err(GrantError::Malformed(_))
        ));
    }

    /// 4) 密钥策略：非 dev 缺失 → 错误；dev → 固定 key；长度不对 → 错误。
    #[test]
    fn key_policy_requires_key_outside_dev() {
        assert!(GrantSigner::from_value(Env::Prod, None).is_err());
        assert!(GrantSigner::from_value(Env::Staging, None).is_err());
        let encoded = base64::engine::general_purpose::STANDARD.encode([3_u8; KEY_LEN]);
        assert!(GrantSigner::from_value(Env::Prod, Some(&encoded)).is_ok());
        let first = GrantSigner::from_value(Env::Dev, None).expect("dev 回退");
        let second = GrantSigner::from_value(Env::Dev, None).expect("dev 回退");
        let token = first.issue(&claims(100)).unwrap();
        assert!(second.verify(&token, 0).is_ok());
        assert!(GrantSigner::from_value(Env::Dev, Some("not-base64!")).is_err());
        let short = base64::engine::general_purpose::STANDARD.encode([1_u8; 16]);
        assert!(GrantSigner::from_value(Env::Dev, Some(&short)).is_err());
    }

    /// 5) subject：run 与 computer 恰好一个；两个都给 → None。
    #[test]
    fn subject_requires_exactly_one_target() {
        let mut request = GrantRequest {
            user_id: "user-a".to_owned(),
            workspace_id: None,
            run_id: Some("run".to_owned()),
            computer_id: None,
            bot_id: None,
        };
        assert_eq!(
            request.subject(),
            Some(GrantSubject::Run {
                run_id: "run".to_owned()
            })
        );
        request.computer_id = Some("computer".to_owned());
        assert_eq!(request.subject(), None);
        request.run_id = None;
        assert_eq!(
            request.subject(),
            Some(GrantSubject::Computer {
                computer_id: "computer".to_owned()
            })
        );
    }

    /// 6) Debug 不泄漏 vault 明文；响应体里明文只出现在 `vault.secrets`。
    #[test]
    fn debug_redacts_plaintext() {
        let issue = VaultIssue {
            status: VaultStatus::Ready,
            fingerprint: Some("fp".to_owned()),
            refs: vec!["A".to_owned()],
            missing: Vec::new(),
            secrets: BTreeMap::from([("A".to_owned(), "super-secret".to_owned())]),
        };
        let debug = format!("{issue:?}");
        assert!(!debug.contains("super-secret"), "{debug}");
        assert!(debug.contains("redacted"));
    }
}

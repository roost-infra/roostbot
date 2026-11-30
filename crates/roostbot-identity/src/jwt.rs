//! Supabase 兼容 JWT 校验。
//!
//! 校验链：`kid` → JWKS 公钥（RS256 / ES256）→ 签名 → `iss` / `aud` / `exp` / `sub`。
//! `org_id` 与 `roles` 取自 Supabase 自定义 claim：优先顶层字段，其次
//! `app_metadata`。**不读 `user_metadata`**——Supabase 里普通用户可自行修改
//! `user_metadata`，拿它做角色/租户等于让用户自封权限。
//!
//! 这是 dsalpa 的 Supabase 形状；Console resolve-user 的兜底解析在 #230 的
//! Console client 接进来后补（见 PR 说明）。

use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use jsonwebtoken::{Algorithm, Header, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{AuthConfig, MAX_LEEWAY_SECS};
use crate::jwks::{JwksCache, JwksFetcher, VerificationKey};

/// 只接受非对称验签算法。Supabase 现网是 RS256（旧项目）或 ES256（新项目）。
const ALLOWED_ALGORITHMS: [Algorithm; 2] = [Algorithm::RS256, Algorithm::ES256];

/// 验签成功后的身份声明。`Principal` 由它构造，保留按租户/角色扩展的位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedClaims {
    pub(crate) user_id: String,
    pub(crate) org_id: Option<String>,
    pub(crate) roles: Vec<String>,
}

/// 校验失败。详情只进日志，不回给客户端（避免探测签名/声明细节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JwtError {
    Malformed(String),
    UnsupportedAlgorithm(String),
    UnknownKey(String),
    Invalid(String),
    Expired,
    NotYetValid,
}

impl std::fmt::Display for JwtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(detail) => write!(f, "令牌格式错误：{detail}"),
            Self::UnsupportedAlgorithm(alg) => write!(f, "不支持的签名算法：{alg}"),
            Self::UnknownKey(kid) => write!(f, "JWKS 中找不到匹配公钥：{kid}"),
            Self::Invalid(detail) => write!(f, "令牌校验失败：{detail}"),
            Self::Expired => write!(f, "令牌已过期（exp）"),
            Self::NotYetValid => write!(f, "令牌尚未生效（nbf）"),
        }
    }
}

impl std::error::Error for JwtError {}

/// 读取"当前 Unix 秒"的函数。生产用系统时钟；单测注入固定时钟，让
/// exp / nbf / leeway 的断言不依赖真实时间。
pub(crate) type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

pub(crate) struct JwtVerifier {
    config: AuthConfig,
    jwks: JwksCache,
    clock: ClockFn,
}

impl JwtVerifier {
    pub(crate) fn new(mut config: AuthConfig, fetcher: Arc<dyn JwksFetcher>) -> Self {
        // 兜底 clamp：`validation` 之外的手工时间检查用饱和运算，但配置值也
        // 不该超过声明上限（env 解析已经拒绝）。
        config.leeway_secs = config.leeway_secs.min(MAX_LEEWAY_SECS);
        let ttl = config.jwks_ttl;
        Self {
            config,
            jwks: JwksCache::new(fetcher, ttl),
            clock: system_clock(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_min_refresh(
        config: AuthConfig,
        fetcher: Arc<dyn JwksFetcher>,
        min_refresh: Duration,
    ) -> Self {
        let ttl = config.jwks_ttl;
        Self {
            config,
            jwks: JwksCache::with_min_refresh(fetcher, ttl, min_refresh),
            clock: system_clock(),
        }
    }

    /// 单测用固定时钟（Unix 秒）：exp/nbf 边界不依赖机器的真实时间。
    #[cfg(test)]
    pub(crate) fn with_clock(
        config: AuthConfig,
        fetcher: Arc<dyn JwksFetcher>,
        now_unix: u64,
    ) -> Self {
        let ttl = config.jwks_ttl;
        Self {
            config,
            jwks: JwksCache::new(fetcher, ttl),
            clock: Arc::new(move || now_unix),
        }
    }

    /// 校验令牌并返回身份声明。错误只用于日志与 401 映射。
    pub(crate) async fn verify(&self, token: &str) -> Result<VerifiedClaims, JwtError> {
        let header = decode_header(token).map_err(|err| JwtError::Malformed(err.to_string()))?;
        let alg = header.alg;
        if !ALLOWED_ALGORITHMS.contains(&alg) {
            return Err(JwtError::UnsupportedAlgorithm(format!("{alg:?}")));
        }

        let keys = self.jwks.keys().await.map_err(|err| {
            tracing::warn!(error = %err, "JWKS 不可用，无法校验 Bearer");
            JwtError::Invalid(err.to_string())
        })?;
        let mut key = find_key(&keys, &header).cloned();
        if key.is_none() {
            // 未知 kid 可能是刚轮换的公钥：强制刷新一次（受节流）再试。
            let refreshed = self.jwks.refresh().await.map_err(|err| {
                tracing::warn!(error = %err, "JWKS 不可用，无法校验 Bearer");
                JwtError::Invalid(err.to_string())
            })?;
            key = find_key(&refreshed, &header).cloned();
        }
        let Some(key) = key else {
            let kid = header.kid.clone().unwrap_or_else(|| "<无>".to_owned());
            return Err(JwtError::UnknownKey(format!("kid={kid}")));
        };

        let mut validation = Validation::new(alg);
        // exp / nbf 自己按注入的时钟校验（见 validate_times）：jsonwebtoken 的
        // 实现是 `now - leeway`，leeway 超过当前 epoch 会下溢 panic；自己的
        // 饱和运算没有这个面，也方便单测固定时间。
        validation.validate_exp = false;
        validation.validate_nbf = false;
        // Supabase 令牌固定带 exp / iss / aud / sub；缺任何一个都视为无效。
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[self.config.issuer.as_str()]);
        validation.set_audience(&[self.config.audience.as_str()]);
        let data = decode::<RawClaims>(token, &key.key, &validation)
            .map_err(|err| JwtError::Invalid(err.to_string()))?;
        validate_times(&data.claims, (self.clock)(), self.config.leeway_secs)?;
        claims_of(&data.claims)
    }
}

/// 在候选公钥里找 kid + 算法都匹配的一把。
fn find_key<'a>(keys: &'a [VerificationKey], header: &Header) -> Option<&'a VerificationKey> {
    keys.iter().find(|key| {
        key.alg == header.alg
            && match (&header.kid, &key.kid) {
                (Some(wanted), Some(actual)) => wanted == actual,
                (Some(_), None) => false,
                // 令牌没标 kid 时，退化为按算法匹配（Supabase 总会带 kid）。
                (None, _) => true,
            }
    })
}

#[derive(Debug, Deserialize)]
struct RawClaims {
    sub: String,
    /// 必填；缺失时 jsonwebtoken 的 required_spec_claims 先拒绝。
    exp: u64,
    /// 可选：没有 nbf 的既有令牌保持可用，有则必须已生效。
    #[serde(default)]
    nbf: Option<u64>,
    #[serde(default)]
    org_id: Option<String>,
    #[serde(default)]
    roles: Option<Roles>,
    /// Supabase 服务端可写、用户不可写的自定义 claim 容器。
    #[serde(default)]
    app_metadata: Option<Value>,
}

/// `roles` 既可能是数组也可能是单个字符串（Console / Auth Hook 两种写法都见过）。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Roles {
    One(String),
    Many(Vec<String>),
}

impl Roles {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(role) => vec![role],
            Self::Many(roles) => roles,
        }
    }
}

/// exp / nbf 的手工时间校验：全部用饱和运算，任意 leeway 都不会溢出。
fn validate_times(claims: &RawClaims, now: u64, leeway_secs: u64) -> Result<(), JwtError> {
    if claims.exp.saturating_add(leeway_secs) < now {
        return Err(JwtError::Expired);
    }
    if let Some(nbf) = claims.nbf
        && nbf > now.saturating_add(leeway_secs)
    {
        return Err(JwtError::NotYetValid);
    }
    Ok(())
}

fn system_clock() -> ClockFn {
    Arc::new(jsonwebtoken::get_current_timestamp)
}

fn claims_of(claims: &RawClaims) -> Result<VerifiedClaims, JwtError> {
    let user_id = claims.sub.trim();
    if user_id.is_empty() {
        return Err(JwtError::Invalid("sub 为空".to_owned()));
    }
    Ok(VerifiedClaims {
        user_id: user_id.to_owned(),
        org_id: resolve_org(claims),
        roles: resolve_roles(claims),
    })
}

fn resolve_org(claims: &RawClaims) -> Option<String> {
    claims
        .org_id
        .as_deref()
        .and_then(trim_non_empty)
        .or_else(|| metadata_string(claims.app_metadata.as_ref(), "org_id"))
}

fn resolve_roles(claims: &RawClaims) -> Vec<String> {
    let mut roles = claims
        .roles
        .as_ref()
        .map(|roles| roles.clone().into_vec())
        .unwrap_or_default();
    if roles.is_empty() {
        roles = metadata_roles(claims.app_metadata.as_ref());
    }
    dedup_roles(roles)
}

/// 任意深度 JSON 对象里的字符串字段；不存在/非字符串/空串都返回 `None`。
fn metadata_string(metadata: Option<&Value>, key: &str) -> Option<String> {
    metadata
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
        .and_then(trim_non_empty)
}

/// `metadata.roles`：字符串或字符串数组。
fn metadata_roles(metadata: Option<&Value>) -> Vec<String> {
    let Some(value) = metadata.and_then(|metadata| metadata.get("roles")) else {
        return Vec::new();
    };
    match value {
        Value::String(role) => vec![role.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn trim_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 去空白、去重且保留首次出现顺序：角色集合的顺序在日志与测试里要稳定。
fn dedup_roles(roles: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::with_capacity(roles.len());
    for role in roles {
        let Some(role) = trim_non_empty(&role) else {
            continue;
        };
        if !result.contains(&role) {
            result.push(role);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    //! 令牌是离线签好的固定夹具（测试 issuer、exp 2100 或 2001），仓库里
    //! 只有公钥 JWKS 与已签名字符串，不保存任何私钥。

    use std::sync::Arc;
    use std::time::Duration;

    use jsonwebtoken::jwk::JwkSet;
    use serde_json::{Value, json};

    use super::{JwtError, JwtVerifier, VerifiedClaims};
    use crate::config::AuthConfig;
    use crate::jwks::test_support::StaticJwksFetcher;

    const ISSUER: &str = "https://project.supabase.co/auth/v1";

    /// 2048-bit RSA 公钥（kid=test-key-1），不是私钥。
    const RSA_1_N: &str = "xjCZK2h2p-3_NDGX_CaJirPBXClRLWmaOq7HytLHOpqVuIrjWRF4ZP93yIok-oSXgPSfE2wTcmRge_LwrymzK8QbdHQsXC5RiWIBby9IbO4T6eFvW8WPul9UqeHpti3KsPAu92RIdoMizdH56ecuG2scmr0_VD-X7XKOTiiVBxQTteJrRFRr_hPLiYj_EenNIKK42tfXxywYVr_Jow7WinDiFFT7VYUM3OJoQy36H3ucnUhsAy__6tyyBmQKUTvxi0LxG76-HdbgxPXE6JXKJTP9UQowt4DYyrbzHl9AT4ZkwOH8iDCl_8z2SpEYEYoSQv8gbUfZKWuBD1c0m2SXYw";
    /// 2048-bit RSA 公钥（kid=test-key-2），不是私钥。
    const RSA_2_N: &str = "qZ9RlHtp3NOSx88lylCOvwLgf1fElnlOgdROeNgnSBSldMM3rqhcpj4uBDmGnvM1aVgxzQMkr6KM68-uBRfFkqiLOfaNYFR6hzFDvbQgovsE1v8ucFJ1bdICFxdDAGVIj--ucOnJh0MTMRMmdk0Rotpwz7dY5KqxUGW1I37C_IpP6PRoa3i9c4ZPPetmXpQCiWM1XcE6DRyGUNoCd-nva1oEqmMOY4uzla63UdWDU702nlns6u-5SyF7-XCDk7MI3JNG94ZJV2A3uIYFIxV-4UTKU8pPEQwWLux3SZAfxPnqVS_WE9QXz95x8TI8AWM9uiaZhrlRRT79kX2Cw5XEwQ";
    const EC_X: &str = "feGgZ0opEsqKp1_7ZOEBtriCIV1WNUHRJVtUmBj-pSY";
    const EC_Y: &str = "vFs8qPORcnMIeZQ1MV94kb6Lfh6in-2kQarTTPaEYWg";

    const RS256_BASE: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMCwib3JnX2lkIjoib3JnLTEiLCJyb2xlcyI6WyJvd25lciIsIm1lbWJlciJdfQ.CkLc8j6JUE8ti56o2n4pDYr94auFZonLCOKB_yaB7JwhND5fNFUsqGoQZN2bAVvmLwyzCqP00yTtPxQw5VY9vE0gwVkHM9pXfhcjf33Q_ruMgPq1qEs6l33vEXPGZGY3Mtmq7nFi7jRJCQsVjTvDYOk06rTOjcX6Ilsbp1XGvoZMglsZFDEj5OmuENIXSWvjyissDTjWUEfA0XxCvbVleAuV_vSax3bE0yWMsLFEpWenD6V7Hv1gYSck6Auj2dBPAF8XT7EdTiGOL4ckRw9RQpmhZNQSuMistVq0k5iHSas4ziqFxd-7i1x0LT0YYYxEFXf0v4s_78w23r1IJ5Do_A";
    const ES256_BASE: &str = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3QtZWMta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMH0.PFz6VtrC1GTfkYVKyufUlOCVpG_fPCTg9KVXxnT1iZRYtFYVHPxgrvQ_6BSZuJ_lo7IK5FB3nQVwH3ZPSjRt4w";
    const USER_METADATA: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMCwidXNlcl9tZXRhZGF0YSI6eyJvcmdfaWQiOiJvcmctZXZpbCIsInJvbGVzIjpbImFkbWluIl19fQ.X_yPpuGKPqpY9wB3ECFJFx0z_1pSpVxhkJtMtwRgdkzd0rY_P5NZJGrdSi9OKmteeCDGWoIO2usRHxxOEiqEFiskq0ZN9Oja89quDsGsP4y2d6ONbjIFABC_P45pKSXiEiGsJDIaidBJXA72A84X-W6Vn0H_bUEmHAY_T67FlijrFmJojbEgUCUI2Npw2sVv2C9zeuakiE49axOOMyUrz9h7w9WCuT6SyVjJr_ZnPvekyw1i9mz16Mp-lcmZMPLsKWdUo3ZwjvGsywN1KTkU22hCVJjDOYTodsrS2zOn8yLdo6xZUmVge9O0KFeVD2ILiOaAwD4ibA10EGgZsfYJnQ";
    const APP_METADATA: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMCwiYXBwX21ldGFkYXRhIjp7Im9yZ19pZCI6Im9yZy1tZXRhIiwicm9sZXMiOiJhZG1pbiJ9fQ.dV0acCtj2Qql5Je7zBNKpw6c_MzIiWgLmH5yadtHqQMJCEn6LjwKMAG7VBwXP4aCypJ9HxaX0S01OfkCa2yCNL7uRdc78FLIZyzH6EJeo6mjPwJ75yPh894c9skzgBo0DESeMRzzJCY_BJsSQP2896zwmjEhFT1x7RNny3kiLV2s0qvncI2ckIjNmW0oPCTCOI7siatohsTO9hNNtM8-iochqYIMet3a4MVUK1zFseEq28gPI6i06ZZizjPu_6sfgDQIBE8RkUfMAMVsjoSxZSFCzFvov0aGWbt8rD1Rii0m__OC5gFbmjmLKr_D2eTLBib6Jp4fgddsGFg_J01X6g";
    const WRONG_AUD: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6Im90aGVyLXNlcnZpY2UiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMH0.olRg5CTXwMs-yYCq49k-BUuBkNAv573eLchZXhUbyWpWuei-jJnrfEbILTTHkqmkwMA9FFGnlzPi0zWTmWmb2Q1xujwhRFQ2q_GwvPRIgP5RfYgzKhGo1n5BMSY4fV620rDnb0X0T-nE8VunV-TxjysaVmgyrv52xv_cC1bNy3LwAR3j0VKEmFefDvwWi0mQz1kQaOP80ZlEZJTYsSLclALeU4Xob6nERvFf8f7018xTVLvwC1vjUgVCvEQgHMFf36RrmjSkYdvi9UUg1yyb3a1El3rNZXwTutRl-8TKgafmgAeHmFPkkkluI4e2iJDcn-ODTiorkYI7J5G2pjYdTA";
    const WRONG_ISS: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL2V2aWwuZXhhbXBsZS9hdXRoL3YxIiwiYXVkIjoiYXV0aGVudGljYXRlZCIsImlhdCI6MTcwMDAwMDAwMCwiZXhwIjo0MTAyNDQ0ODAwfQ.BILcX3X00Qoq-JkufNTcO1F9Bfw7o41RBphN7b0kS0HV8f9Nyl5Vu1OcSXQQRdqN1-o1IyzWxeGlp5jqym2s7E23MXL4i7rHTZIoT0dSkSeEmxRorIRLRtB0t2PoC2Y0919Bm0YIBNdDBjYclAjDjinceG7q-DMjuqWivciwxorqnb04CbOLLZYuK8mPoMPKKaeJ6Sxd2NbiZNFW1KWcN76vcBK8_gdOJ_bIMn_b01UdaAH23KKg1CRqtX7XZpcketlK8eZjbkETOJDmrKEiTmkd_Vhdk3EWkfZqN70kogaI9wteezGa9Y5gzt1hSfRr7LtabLElasxzOVjXXbvQag";
    const EXPIRED: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6MTAwMDAwMDAwMH0.Ti6_7QG8VM8OGYwXfOdCybiyzr_7FOtSNIZHuxk7vjiCtNGVRQWU_wqrIDf7CD7jpPZeh-65cIH1PPG00Ky5UGLflax6q_yW0yvsmoPV9ZKETcCHwCOVn2Sby9BikHtgiYBqOJEx19LWzTp_BvsOtZKmCq6iW_SkABNvRxJJikDF_3IbTo2VEyiNjGCSj4-ZArgL1aJ7Tk1Xfh_PCrasBlcDqxpML-CwgSGwIQwyQHWWdd9xFpRXKn9WHAGKmcLEcRxHlLj8Vluw73_cNcKnF5s-RDjFgmvGeQckosnu0BH23sqAZbqaYVVBClXJxqPKsIo5niNMnxKz7XYgzXpLmA";
    const KEY_2: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTIifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMH0.VgiEmHiOOWAOxs7YwsL4EBfh2mTTs714atI5kcMDQbY_E2iV8ZpYUjlGsDYP5kfWCVn1NThqPVrwYMNdqnWS2ULYADXrFD0FE53oD4DnnXtzPXb-Alc0WDCgGD44AyuHgeMXonbSBCe87B-BMFTfVgmIC96hCrfodoHjnZeED4YelWPMb5B72v6z1M3_yfv1aFLJA5LNctcrY7yy1axyXq4Tw4nK0viu2MlWa5Jq2FxkpaKm_mkr1k0dP4S5yr5Q8MrH144HucUdbPhmD6HfgM7zdHz5-1O73CF4N9h4MZ5Cl56f_h5PkHdkLiyBgvKupliLnlplYDsULNjH-V9QSQ";
    const MISSING_EXP: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDB9.NKlh76bM_kljajTpOYiniYB-yf0_tWd4kGF_phZa1QPhkd1Az1XzVBsJxDoEcXBwAM0Zr-150Xr0m4nG3p7jWby0Qp91xvfbQyOnOcfOpDwhfP8M5GoUwzRKdiV2xSJ09oI5ijDd5zQti_b85kkFvVyDfSft3k0Ixt0n2Trs2QivozUaJNzREvT30PbIr6Odl4ndApFX1B0JKFATQ1p6P9qdPrN-27FZN5GX-_dQK_SxsUBGU6eHev4b-_TGRVwkeKVvLTxZJgva3zOK8eZwajQ3K3v__p-Q5BdtbM4nl3IbOAh8PeCFqVWZ2-5Z9m9RbaBol3rnyZY7buYDB718kA";
    const NOT_YET_VALID: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsIm5iZiI6MTAwMDAwMDEwMCwiZXhwIjo0MTAyNDQ0ODAwfQ.nYf_KRKauM-rigpivenwNO3v7vtY_KTalHMA0M3_g_wxhIAKT_RKXkigY1hU6oYyPbxQEhrwgqIj-D6ejp-4aqZAgrg8j0OsBSBk035pidLx4nex1dsQ6GQCSJPGA0HieLGbNguml1edAJ8-tsNIh43BmEmp0nG_lCR6Stm0IhVTzriAtyzMdGa1nm4dkYp13en2HoUHoTks2yLO6aS4SOT3P_YXSTG5m_a_MtUOZEUD-rYYmCPfLxE7NayI8gaJGt6ffSg8IQ8byFLlwY2itvdOibrsRKLVdlosKCOa-urkceLsCmrEE4r-EbBCGvLnSLwKAJweLI-ol2NXJM6HpA";
    const HS256_CONFUSION: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3Qta2V5LTEifQ.eyJzdWIiOiJ1c2VyLTEiLCJpc3MiOiJodHRwczovL3Byb2plY3Quc3VwYWJhc2UuY28vYXV0aC92MSIsImF1ZCI6ImF1dGhlbnRpY2F0ZWQiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6NDEwMjQ0NDgwMH0.X13mP9sF7mtobD2MIQiER2AJOwmOiJOtE3pap1gn8u8";

    fn rsa_jwk(kid: &str, n: &str) -> Value {
        json!({ "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid, "n": n, "e": "AQAB" })
    }

    fn ec_jwk(kid: &str) -> Value {
        json!({
            "kty": "EC",
            "alg": "ES256",
            "use": "sig",
            "kid": kid,
            "crv": "P-256",
            "x": EC_X,
            "y": EC_Y
        })
    }

    fn jwks(keys: &[Value]) -> JwkSet {
        serde_json::from_value(json!({ "keys": keys })).expect("测试 JWKS JSON 合法")
    }

    fn config() -> AuthConfig {
        AuthConfig::new(
            "https://project.supabase.co/auth/v1/.well-known/jwks.json",
            ISSUER,
        )
    }

    fn verifier(keys: &[Value]) -> (JwtVerifier, Arc<StaticJwksFetcher>) {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks(keys)));
        (JwtVerifier::new(config(), fetcher.clone()), fetcher)
    }

    #[tokio::test]
    async fn verifies_rs256_and_extracts_tenant_claims() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);

        let claims = verifier.verify(RS256_BASE).await.expect("合法令牌");
        assert_eq!(
            claims,
            VerifiedClaims {
                user_id: "user-1".to_owned(),
                org_id: Some("org-1".to_owned()),
                roles: vec!["owner".to_owned(), "member".to_owned()],
            }
        );
    }

    #[tokio::test]
    async fn verifies_es256() {
        let (verifier, _) = verifier(&[ec_jwk("test-ec-key-1")]);

        assert_eq!(
            verifier
                .verify(ES256_BASE)
                .await
                .expect("ES256 令牌")
                .user_id,
            "user-1"
        );
    }

    #[tokio::test]
    async fn tenant_claims_fall_back_to_app_metadata() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);

        let claims = verifier.verify(APP_METADATA).await.expect("合法令牌");
        assert_eq!(claims.org_id.as_deref(), Some("org-meta"));
        assert_eq!(claims.roles, ["admin"]);
    }

    #[tokio::test]
    async fn ignores_user_metadata_for_tenant_claims() {
        // Supabase 的 user_metadata 是用户可写的；不能拿它做 org/角色来源。
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);

        let claims = verifier.verify(USER_METADATA).await.expect("合法令牌");
        assert_eq!(claims.org_id, None, "user_metadata.org_id 不可信");
        assert!(claims.roles.is_empty(), "user_metadata.roles 不可信");
    }

    #[tokio::test]
    async fn rejects_wrong_audience() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        assert!(
            verifier.verify(WRONG_AUD).await.is_err(),
            "aud 不符必须 401"
        );
    }

    #[tokio::test]
    async fn rejects_wrong_issuer() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        assert!(
            verifier.verify(WRONG_ISS).await.is_err(),
            "iss 不符必须 401"
        );
    }

    #[tokio::test]
    async fn rejects_expired_token() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        let err = verifier.verify(EXPIRED).await.expect_err("过期必须 401");
        assert!(matches!(err, JwtError::Expired), "{err}");
    }

    #[tokio::test]
    async fn honours_clock_leeway() {
        // EXPIRED 的 exp = 2001-09-09T01:46:40Z（1_000_000_000）。注入固定
        // 时钟：现在比 exp 晚 10s，leeway=0 拒绝、leeway=30 放行。
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks(&[rsa_jwk(
            "test-key-1",
            RSA_1_N,
        )])));
        let mut config = config();
        let verifier = JwtVerifier::with_clock(config.clone(), fetcher.clone(), 1_000_000_010);
        let err = verifier.verify(EXPIRED).await.expect_err("容差 0 必须拒绝");
        assert!(matches!(err, JwtError::Expired), "{err}");

        config.leeway_secs = 30;
        let verifier = JwtVerifier::with_clock(config, fetcher, 1_000_000_010);
        verifier
            .verify(EXPIRED)
            .await
            .expect("时钟容差内的过期令牌应放行");
    }

    #[tokio::test]
    async fn rejects_not_yet_valid_token() {
        // NOT_YET_VALID 的 nbf = 1_000_000_100，exp 在 2100 年。
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks(&[rsa_jwk(
            "test-key-1",
            RSA_1_N,
        )])));
        let before = JwtVerifier::with_clock(config(), fetcher.clone(), 1_000_000_000);
        let err = before
            .verify(NOT_YET_VALID)
            .await
            .expect_err("nbf 未到必须 401");
        assert!(matches!(err, JwtError::NotYetValid), "{err}");

        let after = JwtVerifier::with_clock(config(), fetcher, 1_000_000_101);
        after.verify(NOT_YET_VALID).await.expect("nbf 已生效");
    }

    #[tokio::test]
    async fn rejects_symmetric_algorithm_confusion() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        let err = verifier
            .verify(HS256_CONFUSION)
            .await
            .expect_err("HS256 必须拒绝");
        assert!(matches!(err, JwtError::UnsupportedAlgorithm(_)), "{err}");
    }

    #[tokio::test]
    async fn refreshes_jwks_for_unknown_kid() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks(&[rsa_jwk(
            "test-key-1",
            RSA_1_N,
        )])));
        let verifier = JwtVerifier::with_min_refresh(config(), fetcher.clone(), Duration::ZERO);

        assert!(verifier.verify(KEY_2).await.is_err(), "旧密钥集没有 kid 2");

        fetcher.replace(jwks(&[
            rsa_jwk("test-key-1", RSA_1_N),
            rsa_jwk("test-key-2", RSA_2_N),
        ]));
        assert_eq!(
            verifier.verify(KEY_2).await.expect("刷新后应通过").user_id,
            "user-1"
        );
        // 首次拉取 + 未知 kid 强制刷新一次 + 已知 kid 前再刷新一次（缓存里只有旧 key）。
        assert_eq!(fetcher.calls(), 3, "未知 kid 会触发一次强制刷新");
    }

    #[tokio::test]
    async fn rotation_revokes_old_key_and_accepts_new_key() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks(&[rsa_jwk(
            "test-key-1",
            RSA_1_N,
        )])));
        let mut config = config();
        config.jwks_ttl = Duration::ZERO; // 每次验签都重新拉取，模拟 TTL 到期
        let verifier = JwtVerifier::new(config, fetcher.clone());

        verifier
            .verify(RS256_BASE)
            .await
            .expect("轮换前旧 key 可用");

        fetcher.replace(jwks(&[rsa_jwk("test-key-2", RSA_2_N)]));
        assert!(
            verifier.verify(RS256_BASE).await.is_err(),
            "轮换后旧 key 必须失效"
        );
        verifier.verify(KEY_2).await.expect("轮换后新 key 必须生效");
    }

    #[tokio::test]
    async fn rejects_unknown_kid() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        let err = verifier.verify(KEY_2).await.expect_err("未知 kid 必须拒绝");
        assert!(matches!(err, JwtError::UnknownKey(_)), "{err}");
    }

    #[tokio::test]
    async fn rejects_malformed_token() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        let err = verifier
            .verify("not-a-jwt")
            .await
            .expect_err("畸形令牌必须拒绝");
        assert!(matches!(err, JwtError::Malformed(_)), "{err}");
    }

    #[tokio::test]
    async fn requires_exp_iss_aud_sub() {
        let (verifier, _) = verifier(&[rsa_jwk("test-key-1", RSA_1_N)]);
        assert!(
            verifier.verify(MISSING_EXP).await.is_err(),
            "缺 exp 必须 401"
        );
    }
}

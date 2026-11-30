//! JWKS 拉取、缓存与轮换。
//!
//! 校验器不信任也不长期持有上游公钥：第一次验签时拉取（懒加载），之后按
//! `ROOSTBOT_JWKS_TTL_SECS` 周期刷新；遇到**未知 kid** 再强制刷新一次
//! （受 `min_refresh` 节流，避免拿伪造 kid 打上游）。
//!
//! 上游短时不可用时沿用上一次成功拉取的公钥（Grace）：JWKS 抖动不应该让
//! 整个 API 变成 401。缓存完全为空时才把错误上抛。
//!
//! 只接受非对称验签公钥（RSA / P-256 EC）。JWKS 里的 `oct`（对称密钥）
//! 与 `use=enc` 的加密公钥一律忽略，避免算法混淆。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey};
use tokio::sync::{Mutex, RwLock};

/// JWKS 响应体上限：Supabase 的密钥集只有几 KB，超过这个体积直接拒绝，
/// 避免恶意/故障上游把内存打满。
const MAX_JWKS_BYTES: usize = 256 * 1024;

/// 强制刷新（未知 kid）与失败重试的最小间隔；TTL 到期后的正常刷新不受它限制。
const DEFAULT_MIN_REFRESH: Duration = Duration::from_secs(10);

/// 单次 JWKS 拉取超时：认证在请求关键路径上，不能让上游拖住整个 API。
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// 上游持续不可用时，最后一次成功拉到的公钥最多再被信任这么久。超过它就是
/// 无法撤销的密钥信任：签名密钥在上游被摘除后，必须有一个本地的失效上限。
const DEFAULT_MAX_STALE: Duration = Duration::from_secs(3600);

/// JWKS 拉取/解析失败。只用于日志与错误映射，不直接回给客户端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JwksError {
    /// 传输/状态码错误。
    Upstream(String),
    /// 响应不是合法 JWKS，或为空。
    Invalid(String),
}

impl std::fmt::Display for JwksError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Upstream(detail) => write!(f, "JWKS 上游错误：{detail}"),
            Self::Invalid(detail) => write!(f, "JWKS 无效：{detail}"),
        }
    }
}

impl std::error::Error for JwksError {}

/// 公钥来源。生产是 HTTP；单测注入固定 JWKS，不联网。
#[async_trait]
pub(crate) trait JwksFetcher: Send + Sync {
    async fn fetch(&self) -> Result<JwkSet, JwksError>;
}

/// 生产实现：GET `SUPABASE_URL`/`ROOSTBOT_JWKS_URL` 指向的密钥集。
pub(crate) struct HttpJwksFetcher {
    client: reqwest::Client,
    url: String,
}

impl HttpJwksFetcher {
    /// `require_https`：非 dev 环境只允许 HTTPS，重定向目标也必须满足同一限制，
    /// 否则可以用一个 3xx 把验签公钥来源换到明文链路。
    pub(crate) fn new(url: impl Into<String>, require_https: bool) -> Result<Self, JwksError> {
        let redirect = if require_https {
            reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 || attempt.url().scheme() != "https" {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            })
        } else {
            reqwest::redirect::Policy::limited(10)
        };
        let client = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(redirect)
            .build()
            .map_err(|err| JwksError::Upstream(format!("构造 HTTP 客户端失败：{err}")))?;
        Ok(Self {
            client,
            url: url.into(),
        })
    }
}

#[async_trait]
impl JwksFetcher for HttpJwksFetcher {
    async fn fetch(&self) -> Result<JwkSet, JwksError> {
        let response = self
            .client
            .get(&self.url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|err| {
                JwksError::Upstream(format!("拉取 {url} 失败：{err}", url = self.url))
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(JwksError::Upstream(format!("JWKS 端点返回 HTTP {status}")));
        }
        if let Some(len) = response.content_length()
            && len > MAX_JWKS_BYTES as u64
        {
            return Err(JwksError::Invalid(format!("JWKS 响应过大：{len} bytes")));
        }
        // 分块读取并在**读取过程中**执行上限：不能先 bytes() 把整个响应缓冲进来
        // 再检查，否则没有 Content-Length 的响应仍可能撑爆内存。
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| JwksError::Upstream(format!("读 JWKS 响应失败：{err}")))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_JWKS_BYTES {
                return Err(JwksError::Invalid(format!(
                    "JWKS 响应超过上限 {MAX_JWKS_BYTES} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|err| JwksError::Invalid(format!("JWKS 不是合法 JSON：{err}")))
    }
}

/// 从 JWKS 里筛出来、可以直接拿去验签的一把公钥。
///
/// `alg` 已收敛到 `RS256` / `ES256`；`kid` 可空（部分 JWKS 不标 kid，
/// 此时只有请求头也没有 kid 才会被使用）。
#[derive(Debug, Clone)]
pub(crate) struct VerificationKey {
    pub(crate) kid: Option<String>,
    pub(crate) alg: Algorithm,
    pub(crate) key: DecodingKey,
}

/// 缓存条目。`Arc<Vec<_>>` 让每个请求只握一份快照，刷新时整体替换。
#[derive(Clone)]
struct CachedKeys {
    keys: Arc<Vec<VerificationKey>>,
    fetched_at: Instant,
}

/// 带缓存的 JWKS 提供者。
pub(crate) struct JwksCache {
    fetcher: Arc<dyn JwksFetcher>,
    ttl: Duration,
    min_refresh: Duration,
    max_stale: Duration,
    state: RwLock<Option<CachedKeys>>,
    refresh: Mutex<RefreshState>,
}

#[derive(Default)]
struct RefreshState {
    /// 最近一次真正打上游的时间（成功/失败都算），用于未知 kid 的节流。
    last_attempt: Option<Instant>,
    /// 最近一次失败时间，只用于"失败退避"；成功会清零。
    last_failure: Option<Instant>,
}

impl JwksCache {
    pub(crate) fn new(fetcher: Arc<dyn JwksFetcher>, ttl: Duration) -> Self {
        Self::with_min_refresh(fetcher, ttl, DEFAULT_MIN_REFRESH)
    }

    pub(crate) fn with_min_refresh(
        fetcher: Arc<dyn JwksFetcher>,
        ttl: Duration,
        min_refresh: Duration,
    ) -> Self {
        Self {
            fetcher,
            ttl,
            min_refresh,
            max_stale: DEFAULT_MAX_STALE,
            state: RwLock::new(None),
            refresh: Mutex::new(RefreshState::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_max_stale(mut self, max_stale: Duration) -> Self {
        self.max_stale = max_stale;
        self
    }

    /// 返回当前验签公钥；缓存过期或为空时拉一次。
    pub(crate) async fn keys(&self) -> Result<Arc<Vec<VerificationKey>>, JwksError> {
        if let Some(cached) = self.fresh_copy().await {
            return Ok(cached.keys);
        }
        self.load(false).await
    }

    /// 未知 kid 时的强制刷新。受 `min_refresh` 节流：刚拉过就复用缓存。
    pub(crate) async fn refresh(&self) -> Result<Arc<Vec<VerificationKey>>, JwksError> {
        self.load(true).await
    }

    async fn fresh_copy(&self) -> Option<CachedKeys> {
        let cached = self.state.read().await;
        cached
            .as_ref()
            .filter(|cached| self.is_fresh(cached))
            .cloned()
    }

    /// 只有"没超过 TTL 且没超过信任上限"才算新鲜。TTL 配得比 max_stale 还长
    /// 时（例如 TTL=7200s），也不能把超过 1h 的公钥直接当新鲜返回；否则
    /// 上游撤销密钥后的信任上限会被这条缓存路径绕过。
    fn is_fresh(&self, cached: &CachedKeys) -> bool {
        let age = cached.fetched_at.elapsed();
        !self.ttl.is_zero() && age < self.ttl && age < self.max_stale
    }

    /// 缓存还能不能当"上游暂时不可用"的降级公钥用。
    fn usable_stale(&self, cached: &CachedKeys) -> bool {
        cached.fetched_at.elapsed() < self.max_stale
    }

    fn stale_error(&self) -> JwksError {
        JwksError::Upstream(format!(
            "JWKS 缓存已超过 {}s 未能刷新，拒绝继续信任旧公钥",
            self.max_stale.as_secs()
        ))
    }

    /// 单飞拉取：同一时刻只有一个请求打上游，其余等锁后复用结果。
    ///
    /// `min_refresh` 也用于**失败退避**：上游挂掉且没有缓存时，退避窗口内的
    /// 请求直接失败，不再逐个等 5s 超时，避免把登录阻塞放大成上游 DDoS。
    async fn load(&self, force: bool) -> Result<Arc<Vec<VerificationKey>>, JwksError> {
        let mut refresh = self.refresh.lock().await;
        let cached = self.state.read().await.clone();

        if !force {
            if let Some(cached) = cached.as_ref().filter(|cached| self.is_fresh(cached)) {
                return Ok(cached.keys.clone());
            }
            // 缓存过期后允许正常刷新；但如果上一次刷新**失败**，退避窗口内
            // 直接复用旧公钥（或失败），不逐个请求等上游超时。
            if let Some(failed_at) = refresh.last_failure
                && failed_at.elapsed() < self.min_refresh
            {
                return match cached {
                    Some(cached) if self.usable_stale(&cached) => Ok(cached.keys),
                    Some(_) => Err(self.stale_error()),
                    None => Err(self.backoff_error()),
                };
            }
        } else if let Some(last) = refresh.last_attempt
            // 未知 kid 的强制刷新按"最近一次尝试"节流：成功或失败都算。
            && last.elapsed() < self.min_refresh
        {
            return match cached {
                Some(cached) if self.usable_stale(&cached) => Ok(cached.keys),
                Some(_) => Err(self.stale_error()),
                None => Err(self.backoff_error()),
            };
        }

        refresh.last_attempt = Some(Instant::now());
        match self.fetcher.fetch().await {
            Ok(set) => {
                refresh.last_failure = None;
                let keys = verification_keys(&set);
                if keys.is_empty() {
                    tracing::warn!("JWKS 中没有可用的 RS256/ES256 验签公钥");
                }
                let cached = CachedKeys {
                    keys: Arc::new(keys),
                    fetched_at: Instant::now(),
                };
                let keys = cached.keys.clone();
                *self.state.write().await = Some(cached);
                Ok(keys)
            }
            Err(err) => {
                refresh.last_failure = Some(Instant::now());
                if let Some(cached) = cached {
                    if self.usable_stale(&cached) {
                        tracing::warn!(error = %err, "JWKS 拉取失败，沿用上一次缓存的公钥");
                        Ok(cached.keys)
                    } else {
                        tracing::warn!(error = %err, "JWKS 拉取失败且缓存已超过信任上限");
                        Err(self.stale_error())
                    }
                } else {
                    tracing::warn!(error = %err, "JWKS 拉取失败且没有缓存");
                    Err(err)
                }
            }
        }
    }

    fn backoff_error(&self) -> JwksError {
        JwksError::Upstream(format!(
            "JWKS 拉取退避中（{}s 内不重试）",
            self.min_refresh.as_secs()
        ))
    }
}

/// 把 JWKS 文档筛成可用公钥列表。
fn verification_keys(set: &JwkSet) -> Vec<VerificationKey> {
    set.keys.iter().filter_map(verification_key).collect()
}

fn verification_key(jwk: &Jwk) -> Option<VerificationKey> {
    if matches!(
        jwk.common.public_key_use,
        Some(PublicKeyUse::Encryption | PublicKeyUse::Other(_))
    ) {
        return None;
    }
    if let Some(operations) = &jwk.common.key_operations
        && !operations
            .iter()
            .any(|operation| matches!(operation, KeyOperations::Verify))
    {
        return None;
    }
    let alg = jwk_algorithm(jwk)?;
    if !matches!(alg, Algorithm::RS256 | Algorithm::ES256) {
        return None;
    }
    // ES256 只接受 P-256；P-384 的 x/y 长度不同，混用会让验签结论不可预期。
    if alg == Algorithm::ES256 {
        match &jwk.algorithm {
            AlgorithmParameters::EllipticCurve(params) if params.curve == EllipticCurve::P256 => {}
            _ => return None,
        }
    }
    let key = DecodingKey::from_jwk(jwk).ok()?;
    Some(VerificationKey {
        kid: jwk.common.key_id.clone(),
        alg,
        key,
    })
}

/// JWK 声明的算法；没声明时按 kty/crv 推断（RSA → RS256，P-256 EC → ES256）。
fn jwk_algorithm(jwk: &Jwk) -> Option<Algorithm> {
    if let Some(alg) = jwk.common.key_algorithm {
        return Algorithm::try_from(alg).ok();
    }
    match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => Some(Algorithm::RS256),
        AlgorithmParameters::EllipticCurve(params) if params.curve == EllipticCurve::P256 => {
            Some(Algorithm::ES256)
        }
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! 单测用的固定 JWKS 来源：不联网，可随时替换成"轮换后的密钥集"。

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jsonwebtoken::jwk::JwkSet;

    use super::{JwksError, JwksFetcher};

    pub(crate) struct StaticJwksFetcher {
        set: Mutex<Option<JwkSet>>,
        calls: AtomicUsize,
        failing: std::sync::atomic::AtomicBool,
    }

    impl StaticJwksFetcher {
        pub(crate) fn new(set: JwkSet) -> Self {
            Self {
                set: Mutex::new(Some(set)),
                calls: AtomicUsize::new(0),
                failing: std::sync::atomic::AtomicBool::new(false),
            }
        }

        pub(crate) fn set_failing(&self, failing: bool) {
            self.failing.store(failing, Ordering::SeqCst);
        }

        pub(crate) fn replace(&self, set: JwkSet) {
            *self.set.lock().expect("测试 JWKS 锁未被 poison") = Some(set);
        }

        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl JwksFetcher for StaticJwksFetcher {
        async fn fetch(&self) -> Result<JwkSet, JwksError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(JwksError::Upstream("模拟拉取失败".to_owned()));
            }
            self.set
                .lock()
                .expect("测试 JWKS 锁未被 poison")
                .clone()
                .ok_or_else(|| JwksError::Invalid("测试 JWKS 为空".to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use jsonwebtoken::Algorithm;
    use jsonwebtoken::jwk::JwkSet;

    use super::test_support::StaticJwksFetcher;
    use super::{JwksCache, JwksError, verification_keys};

    const RSA_N: &str = "xjCZK2h2p-3_NDGX_CaJirPBXClRLWmaOq7HytLHOpqVuIrjWRF4ZP93yIok-oSXgPSfE2wTcmRge_LwrymzK8QbdHQsXC5RiWIBby9IbO4T6eFvW8WPul9UqeHpti3KsPAu92RIdoMizdH56ecuG2scmr0_VD-X7XKOTiiVBxQTteJrRFRr_hPLiYj_EenNIKK42tfXxywYVr_Jow7WinDiFFT7VYUM3OJoQy36H3ucnUhsAy__6tyyBmQKUTvxi0LxG76-HdbgxPXE6JXKJTP9UQowt4DYyrbzHl9AT4ZkwOH8iDCl_8z2SpEYEYoSQv8gbUfZKWuBD1c0m2SXYw";

    fn jwks() -> JwkSet {
        serde_json::from_value(serde_json::json!({
            "keys": [
                {
                    "kty": "RSA",
                    "alg": "RS256",
                    "use": "sig",
                    "kid": "rsa-1",
                    "n": RSA_N,
                    "e": "AQAB"
                },
                {
                    "kty": "EC",
                    "alg": "ES256",
                    "use": "sig",
                    "kid": "ec-1",
                    "crv": "P-256",
                    "x": "feGgZ0opEsqKp1_7ZOEBtriCIV1WNUHRJVtUmBj-pSY",
                    "y": "vFs8qPORcnMIeZQ1MV94kb6Lfh6in-2kQarTTPaEYWg"
                },
                {
                    "kty": "oct",
                    "alg": "HS256",
                    "kid": "hmac-1",
                    "k": "c2VjcmV0"
                },
                {
                    "kty": "RSA",
                    "alg": "RS256",
                    "use": "enc",
                    "kid": "enc-1",
                    "n": RSA_N,
                    "e": "AQAB"
                }
            ]
        }))
        .expect("测试 JWKS JSON 合法")
    }

    #[test]
    fn keeps_only_asymmetric_signature_keys() {
        let keys = verification_keys(&jwks());
        let kids: Vec<_> = keys.iter().filter_map(|key| key.kid.as_deref()).collect();
        assert_eq!(kids, ["rsa-1", "ec-1"], "只保留 RS256/ES256 验签公钥");
        assert_eq!(keys[0].alg, Algorithm::RS256);
        assert_eq!(keys[1].alg, Algorithm::ES256);
    }

    #[test]
    fn rejects_empty_jwks_document() {
        let parsed: JwkSet =
            serde_json::from_value(serde_json::json!({ "keys": [] })).expect("空 JWKS 是合法 JSON");
        assert!(verification_keys(&parsed).is_empty());
    }

    #[tokio::test]
    async fn caches_keys_until_ttl() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks()));
        let cache = JwksCache::new(fetcher.clone(), Duration::from_secs(300));

        assert_eq!(cache.keys().await.expect("首次拉取").len(), 2);
        assert_eq!(cache.keys().await.expect("命中缓存").len(), 2);
        assert_eq!(fetcher.calls(), 1, "TTL 内不应重复拉取");
    }

    #[tokio::test]
    async fn refreshes_after_ttl_expiry() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks()));
        // ttl=0 表示每次都过期，等价于"轮换后立刻生效"。
        let cache = JwksCache::new(fetcher.clone(), Duration::ZERO);

        assert_eq!(cache.keys().await.expect("拉取").len(), 2);
        assert_eq!(cache.keys().await.expect("再次拉取").len(), 2);
        assert_eq!(fetcher.calls(), 2);
    }

    #[tokio::test]
    async fn force_refresh_picks_up_rotated_keys() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks()));
        let cache =
            JwksCache::with_min_refresh(fetcher.clone(), Duration::from_secs(300), Duration::ZERO);

        assert_eq!(cache.keys().await.expect("首次拉取").len(), 2);
        let rotated: JwkSet = serde_json::from_value(serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "alg": "RS256",
                "use": "sig",
                "kid": "rsa-2",
                "n": "qZ9RlHtp3NOSx88lylCOvwLgf1fElnlOgdROeNgnSBSldMM3rqhcpj4uBDmGnvM1aVgxzQMkr6KM68-uBRfFkqiLOfaNYFR6hzFDvbQgovsE1v8ucFJ1bdICFxdDAGVIj--ucOnJh0MTMRMmdk0Rotpwz7dY5KqxUGW1I37C_IpP6PRoa3i9c4ZPPetmXpQCiWM1XcE6DRyGUNoCd-nva1oEqmMOY4uzla63UdWDU702nlns6u-5SyF7-XCDk7MI3JNG94ZJV2A3uIYFIxV-4UTKU8pPEQwWLux3SZAfxPnqVS_WE9QXz95x8TI8AWM9uiaZhrlRRT79kX2Cw5XEwQ",
                "e": "AQAB"
            }]
        }))
        .expect("轮换 JWKS JSON 合法");
        fetcher.replace(rotated);

        let keys = cache.refresh().await.expect("强制刷新");
        let kids: Vec<_> = keys.iter().filter_map(|key| key.kid.as_deref()).collect();
        assert_eq!(kids, ["rsa-2"]);
        assert_eq!(fetcher.calls(), 2);
    }

    #[tokio::test]
    async fn keeps_last_good_keys_when_upstream_fails() {
        struct FailingFetcher {
            calls: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl super::JwksFetcher for FailingFetcher {
            async fn fetch(&self) -> Result<JwkSet, JwksError> {
                let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    Ok(jwks())
                } else {
                    Err(JwksError::Upstream("模拟 500".to_owned()))
                }
            }
        }

        let cache = JwksCache::with_min_refresh(
            Arc::new(FailingFetcher {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Duration::ZERO,
            Duration::ZERO,
        );

        assert_eq!(cache.keys().await.expect("首次成功").len(), 2);
        assert_eq!(
            cache.keys().await.expect("失败时沿用缓存").len(),
            2,
            "上游失败不应把已缓存的公钥丢掉"
        );
    }
    #[tokio::test]
    async fn backs_off_after_failed_fetch_without_cache() {
        struct AlwaysFailing {
            calls: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl super::JwksFetcher for AlwaysFailing {
            async fn fetch(&self) -> Result<JwkSet, JwksError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(JwksError::Upstream("模拟 500".to_owned()))
            }
        }

        let fetcher = Arc::new(AlwaysFailing {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cache = JwksCache::new(fetcher.clone(), Duration::from_secs(300));

        assert!(cache.keys().await.is_err(), "没有缓存时拉取失败");
        assert!(cache.keys().await.is_err(), "退避窗口内直接失败");
        assert_eq!(
            fetcher.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "退避窗口内不应重复打上游"
        );
    }
    #[tokio::test]
    async fn stale_keys_are_not_trusted_beyond_the_limit() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks()));
        let cache = JwksCache::with_min_refresh(fetcher.clone(), Duration::ZERO, Duration::ZERO)
            .with_max_stale(Duration::ZERO);

        assert_eq!(cache.keys().await.expect("首次拉取").len(), 2);
        fetcher.set_failing(true);
        assert!(
            cache.keys().await.is_err(),
            "刷新失败且缓存超过信任上限时必须 fail closed，不能无限信任旧公钥"
        );
    }
    #[tokio::test]
    async fn max_stale_bounds_the_fresh_cache_too() {
        let fetcher = Arc::new(StaticJwksFetcher::new(jwks()));
        // TTL 比信任上限还长：缓存年龄超过 max_stale 后必须去刷新，不能
        // 因为"还在 TTL 内"就无限信任旧公钥。
        let cache =
            JwksCache::with_min_refresh(fetcher.clone(), Duration::from_secs(7200), Duration::ZERO)
                .with_max_stale(Duration::ZERO);

        assert_eq!(cache.keys().await.expect("首次拉取").len(), 2);
        assert_eq!(cache.keys().await.expect("超过信任上限会刷新").len(), 2);

        fetcher.set_failing(true);
        assert!(
            cache.keys().await.is_err(),
            "刷新失败且超过信任上限时必须拒绝认证"
        );
    }
}

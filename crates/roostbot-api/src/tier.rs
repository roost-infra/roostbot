//! 套餐等级的进程内缓存（#234）。
//!
//! Console 的 validate（`GET /api/auth/validate`，经 [`ConsoleBillingClient`]）
//! 是套餐与额度的唯一真相：`access_tier` 决定模型锁定，`plan_display_name`
//! 决定前端展示。缓存有两个写入点：
//!
//! - `GET /api/v1/billing/roost` 每次成功读到 validate 都记录 `access_tier`；
//! - 其它已认证请求在缓存未命中 / 过期时由 [`refresh_request`] 用这个请求的
//!   Bearer 先刷新一次，避免 300 秒后掉回本地档位。
//!
//! 缓存是**优化，不是真相**：Console 未配置 / 刷新失败时一律降级到本地
//! `users.plan_tier`（它只是 fallback，不再单独作为真相）。进程重启后缓存清空，
//! 行为退回旧路径，不会伪造更高级别的权限。刷新失败有 [`TIER_REFRESH_BACKOFF`]
//! 冷却：Console 故障时不会每个请求都等一次上游超时。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, Request};
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;

use roostbot_billing::ConsoleBillingClient;

use crate::auth::Principal;
use crate::state::AppState;

/// 缓存有效期。交互式页面刷新一次就够新；过期后下一次已认证请求重新刷新。
pub const TIER_CACHE_TTL: Duration = Duration::from_secs(300);

/// 刷新失败后的冷却。Console 不可达 / 拒绝时这段时间内直接用本地档位，
/// 不再每个请求都等一次上游超时。
pub const TIER_REFRESH_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
struct Entry {
    tier: u32,
    expires_at: Instant,
}

/// 一次刷新（单飞 + 失败冷却）。按用户保存；成功的刷新会删掉这条记录。
#[derive(Debug, Default)]
struct RefreshSlot {
    in_flight: bool,
    retry_after: Option<Instant>,
}

/// 按用户缓存 Console `access_tier`。`Mutex` 足够：只在请求路径里做一次
/// `HashMap` 查找 / 写入，没有跨 await 持锁。
#[derive(Debug)]
pub struct TierCache {
    ttl: Duration,
    backoff: Duration,
    entries: Mutex<HashMap<String, Entry>>,
    refreshes: Mutex<HashMap<String, RefreshSlot>>,
}

impl Default for TierCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TierCache {
    /// 生产默认 TTL。
    #[must_use]
    pub fn new() -> Self {
        Self::with_ttl(TIER_CACHE_TTL)
    }

    /// 显式 TTL（测试用；TTL 为零 = 立刻过期）。
    #[must_use]
    pub fn with_ttl(ttl: Duration) -> Self {
        Self::new_with(ttl, TIER_REFRESH_BACKOFF)
    }

    /// 显式 TTL + 失败冷却（测试用；冷却为零 = 立刻允许重试）。
    #[cfg(test)]
    fn with_ttl_and_backoff(ttl: Duration, backoff: Duration) -> Self {
        Self::new_with(ttl, backoff)
    }

    fn new_with(ttl: Duration, backoff: Duration) -> Self {
        Self {
            ttl,
            backoff,
            entries: Mutex::new(HashMap::new()),
            refreshes: Mutex::new(HashMap::new()),
        }
    }

    /// 记下一次 validate 的 `access_tier`。
    ///
    /// `access_tier = -1` 是 Console 明确回答“没有该产品权限”，归一成 0：
    /// 让所有付费模型保持锁定，而不是退回本地可能过期的付费档位。
    pub fn record(&self, user_id: &str, access_tier: i64) {
        let tier = u32::try_from(access_tier.max(0)).unwrap_or(u32::MAX);
        self.record_tier(user_id, tier);
    }

    /// 记下已经归一化的档位（模型初始化等内部路径用）。
    pub fn record_tier(&self, user_id: &str, tier: u32) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.insert(
            user_id.to_owned(),
            Entry {
                tier,
                expires_at: Instant::now() + self.ttl,
            },
        );
    }

    /// 当前有效档位；没命中或已过期返回 `None`（调用方降级到本地）。
    #[must_use]
    pub fn get(&self, user_id: &str) -> Option<u32> {
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tier = entries
            .get(user_id)
            .filter(|entry| entry.expires_at > now)
            .map(|entry| entry.tier);
        if tier.is_none() {
            entries.remove(user_id);
        }
        tier
    }

    /// 尝试占用一次刷新：冷却中 / 已有并发请求在刷新时返回 `false`。
    fn begin_refresh(&self, user_id: &str) -> bool {
        let now = Instant::now();
        let mut refreshes = self
            .refreshes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = refreshes.entry(user_id.to_owned()).or_default();
        if slot.in_flight || slot.retry_after.is_some_and(|until| until > now) {
            return false;
        }
        slot.in_flight = true;
        slot.retry_after = None;
        true
    }

    /// 结束一次刷新：成功写入档位并清掉记录；失败进入冷却，缓存保持未命中
    /// （后续请求继续回退本地档位）。
    fn finish_refresh(&self, user_id: &str, access_tier: Option<i64>) {
        {
            let mut refreshes = self
                .refreshes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match access_tier {
                Some(_) => {
                    refreshes.remove(user_id);
                }
                None => {
                    if let Some(slot) = refreshes.get_mut(user_id) {
                        slot.in_flight = false;
                        slot.retry_after = Some(Instant::now() + self.backoff);
                    }
                }
            }
        }
        if let Some(access_tier) = access_tier {
            self.record(user_id, access_tier);
        }
    }
}

/// 当前用户的套餐档位：缓存命中 → Console `access_tier`；否则 → 本地
/// `users.plan_tier`（旧行为，保证 Console 未配置时完全可用）。
///
/// 缓存未命中 / 过期时，请求路径已经由 [`refresh_request`] 先刷新过一次；
/// 内部任务（没有请求/Bearer）走 [`plan_tier_for_user`] 时直接按本地档位降级。
pub async fn plan_tier(state: &AppState, principal: &Principal) -> u32 {
    plan_tier_for_user(state, &principal.user_id).await
}

/// 只知道 user id 的调用点（内部任务、电脑配额等）。
///
/// 这些路径没有用户 Bearer，无法刷新 Console 档位；缓存未命中 / 过期时按
/// 本地 `users.plan_tier` 降级。
pub async fn plan_tier_for_user(state: &AppState, user_id: &str) -> u32 {
    if let Some(tier) = state.tiers.get(user_id) {
        return tier;
    }
    let principal = Principal::new(user_id);
    crate::auth::plan_tier(state.stores.user.as_ref(), &principal).await
}

/// 请求级档位刷新（router 的 tier 中间件调用）：缓存未命中 / 过期时，用这个
/// 请求的 Bearer 先调一次 Console validate 刷新 `access_tier`。
///
/// 只有能解析出 [`Principal`] 的请求（带合法 Bearer）才刷新；Console 未配置 /
/// 刷新失败时静默放行——handler 里的 [`plan_tier`] 仍回退本地 `users.plan_tier`。
pub async fn refresh_request(state: &AppState, request: Request, next: Next) -> Response {
    let Some(authorization) = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return next.run(request).await;
    };

    // 中间件先解析一次身份（handler 的提取器还会再解析一遍）：没有合法 Bearer
    // 时交给 handler 回 401，不替它拒绝。
    let (mut parts, body) = request.into_parts();
    if let Ok(principal) = Principal::from_request_parts(&mut parts, state).await {
        refresh(state, &principal, &authorization).await;
    }
    next.run(Request::from_parts(parts, body)).await
}

/// 用一个请求的 Bearer 刷新档位（缓存新鲜时一次网络请求都不发）。
async fn refresh(state: &AppState, principal: &Principal, authorization: &str) {
    let user_id = principal.user_id.as_str();
    if state.tiers.get(user_id).is_some() {
        return;
    }
    let Some(base) = state.integrations.console_base_url.as_deref() else {
        return; // Console 未配置：保持离线降级
    };
    if !state.tiers.begin_refresh(user_id) {
        return; // 失败冷却中 / 另一个请求正在刷新
    }
    let access_tier = fetch_access_tier(base, authorization).await;
    if access_tier.is_none() {
        tracing::debug!(
            user_id = %principal.user_id,
            "Console 档位刷新失败；本请求回退本地 users.plan_tier"
        );
    }
    state.tiers.finish_refresh(user_id, access_tier);
}

/// 读 Console validate 的 `access_tier`。非 2xx、非 validate 形状与网络失败都
/// 返回 `None`（调用方回退本地档位）。
async fn fetch_access_tier(base: &str, authorization: &str) -> Option<i64> {
    let upstream = ConsoleBillingClient::new(base)
        .fetch_validate(Some(authorization))
        .await
        .ok()?;
    if !upstream.status.is_success() {
        return None;
    }
    access_tier_from_validate(&upstream.body)
}

/// 从 validate 响应体里取 `access_tier`（其它形状返回 `None`）。
fn access_tier_from_validate(body: &[u8]) -> Option<i64> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value.get("access_tier")?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_tier_is_returned_and_negative_means_zero() {
        let cache = TierCache::new();
        cache.record("user-a", 2);
        assert_eq!(cache.get("user-a"), Some(2));
        assert_eq!(cache.get("user-b"), None, "按用户隔离");

        cache.record("user-a", -1);
        assert_eq!(
            cache.get("user-a"),
            Some(0),
            "Console 说没有产品权限时按 tier 0 锁定"
        );
    }

    #[test]
    fn entries_expire() {
        let cache = TierCache::with_ttl(Duration::ZERO);
        cache.record("user-a", 3);
        assert_eq!(cache.get("user-a"), None, "TTL 到期后必须降级到本地");
    }

    #[test]
    fn refresh_is_single_flight_and_success_clears_the_slot() {
        let cache = TierCache::with_ttl_and_backoff(Duration::ZERO, Duration::ZERO);

        assert!(cache.begin_refresh("user-a"), "第一次刷新可以开始");
        assert!(
            !cache.begin_refresh("user-a"),
            "同一个用户的并发刷新只允许一个"
        );
        cache.finish_refresh("user-a", Some(2));
        assert!(
            cache.begin_refresh("user-a"),
            "成功刷新后记录被清掉，仍可再刷新"
        );
    }

    #[test]
    fn failure_backoff_blocks_retries_until_it_expires() {
        let cache =
            TierCache::with_ttl_and_backoff(Duration::from_secs(60), Duration::from_secs(60));
        assert!(cache.begin_refresh("user-a"));
        cache.finish_refresh("user-a", None);
        assert!(!cache.begin_refresh("user-a"), "失败冷却期内不再打 Console");

        let cache = TierCache::with_ttl_and_backoff(Duration::from_secs(60), Duration::ZERO);
        assert!(cache.begin_refresh("user-a"));
        cache.finish_refresh("user-a", None);
        assert!(cache.begin_refresh("user-a"), "冷却结束后允许重试");
    }

    #[test]
    fn validate_body_yields_access_tier() {
        assert_eq!(
            access_tier_from_validate(br#"{"access_tier":2,"quota":{"allowed":true}}"#),
            Some(2)
        );
        assert_eq!(
            access_tier_from_validate(br#"{"access_tier":-1}"#),
            Some(-1),
            "负档位原样交给 record 归一成 0"
        );
        assert_eq!(
            access_tier_from_validate(br#"{"balance":12.5}"#),
            None,
            "非 validate 形状不可信"
        );
        assert_eq!(access_tier_from_validate(b"not-json"), None);
    }
}

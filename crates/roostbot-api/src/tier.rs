//! 套餐等级的进程内缓存（#234）。
//!
//! Console 的 `POST /api/auth/validate` 是套餐与额度的唯一真相：`access_tier`
//! 决定模型锁定，`plan_display_name` 决定前端展示。`GET /api/v1/billing/roost`
//! 每次成功读到 validate 都把 `access_tier` 记进这里，其它请求（模型清单、
//! 起回合、工作区配额）优先读缓存，避免每个请求都打一次 Console。
//!
//! 缓存是**优化，不是真相**：过期 / 没命中 / Console 不可达时一律降级到本地
//! `users.plan_tier`（它只是 fallback，不再单独作为真相）。进程重启后缓存清空，
//! 行为退回旧路径，不会伪造更高级别的权限。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::auth::Principal;
use crate::state::AppState;

/// 缓存有效期。交互式页面刷新一次就够新；过期后回退本地档位。
pub const TIER_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy)]
struct Entry {
    tier: u32,
    expires_at: Instant,
}

/// 按用户缓存 Console `access_tier`。`Mutex` 足够：只在请求路径里做一次
/// `HashMap` 查找 / 写入，没有跨 await 持锁。
#[derive(Debug)]
pub struct TierCache {
    ttl: Duration,
    entries: Mutex<HashMap<String, Entry>>,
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
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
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
}

/// 当前用户的套餐档位：缓存命中 → Console `access_tier`；否则 → 本地
/// `users.plan_tier`（旧行为，保证 Console 未配置时完全可用）。
pub async fn plan_tier(state: &AppState, principal: &Principal) -> u32 {
    plan_tier_for_user(state, &principal.user_id).await
}

/// 只知道 user id 的调用点（内部任务、电脑配额等）。
pub async fn plan_tier_for_user(state: &AppState, user_id: &str) -> u32 {
    if let Some(tier) = state.tiers.get(user_id) {
        return tier;
    }
    let principal = Principal::new(user_id);
    crate::auth::plan_tier(state.stores.user.as_ref(), &principal).await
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
}

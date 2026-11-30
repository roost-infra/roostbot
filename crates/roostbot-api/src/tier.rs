//! 套餐等级的唯一读取入口（issue #234）。
//!
//! 真相在 Console 的 `access_tier`（`POST /api/auth/validate`）。本地
//! `users.plan_tier` 只作**缓存 / 降级**：
//!
//! - Console 已配置且 validate 成功 → 用 `access_tier`，进程内缓存 60 秒；
//! - 未配置 / 不可达 / 响应里没有 tier → 回退到本地 `users.plan_tier`。
//!
//! 缓存按 `user_id` 存，挂在 [`AppState`] 上而不是全局静态：测试各自建状态，
//! 不会把假 Console 的 tier 泄漏到下一个用例。需要立刻看到 Console 变化时
//! 调 [`ConsoleTierCache::invalidate`] / [`ConsoleTierCache::clear`]。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::auth::Principal;
use crate::state::AppState;
use roostbot_billing::decode_secret;

/// Console tier 的进程内 TTL。到期后下一次读重新 validate。
pub const CONSOLE_TIER_TTL: Duration = Duration::from_secs(60);

struct Entry {
    tier: u32,
    plan: Option<String>,
    fetched_at: Instant,
}

/// 进程内 tier 缓存。故意不存密钥，只存"Console 说这个用户是什么档"。
#[derive(Default)]
pub struct ConsoleTierCache {
    entries: Mutex<HashMap<String, Entry>>,
}

impl ConsoleTierCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, user_id: &str) -> Option<(u32, Option<String>)> {
        let entries = self.entries.lock().expect("tier 缓存锁未中毒");
        entries.get(user_id).and_then(|entry| {
            if entry.fetched_at.elapsed() < CONSOLE_TIER_TTL {
                Some((entry.tier, entry.plan.clone()))
            } else {
                None
            }
        })
    }

    fn put(&self, user_id: &str, tier: u32, plan: Option<String>) {
        let mut entries = self.entries.lock().expect("tier 缓存锁未中毒");
        entries.insert(
            user_id.to_owned(),
            Entry {
                tier,
                plan,
                fetched_at: Instant::now(),
            },
        );
    }

    /// 丢掉一个用户的缓存（测试或订阅变更回调用）。
    pub fn invalidate(&self, user_id: &str) {
        let mut entries = self.entries.lock().expect("tier 缓存锁未中毒");
        entries.remove(user_id);
    }

    /// 清空全部缓存。
    pub fn clear(&self) {
        let mut entries = self.entries.lock().expect("tier 缓存锁未中毒");
        entries.clear();
    }
}

/// Console 给出的套餐事实（tier + 展示名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolePlan {
    pub access_tier: u32,
    pub plan_display_name: Option<String>,
}

/// 读 Console 的套餐/tier。未配置或失败返回 `None`，由调用方降级。
pub async fn console_plan(state: &AppState, user_id: &str) -> Option<ConsolePlan> {
    if let Some((tier, plan)) = state.console_tiers.get(user_id) {
        return Some(ConsolePlan {
            access_tier: tier,
            plan_display_name: plan,
        });
    }

    let base = state.integrations.console_base_url.as_deref()?;
    let service = state.integrations.console_service.as_ref()?;
    let secret = decode_secret(service.secret_base64())?;
    let client = roostbot_billing::ConsoleClient::new(base, service.name(), secret);
    match client.validate_user(user_id).await {
        Ok(validate) => {
            let tier = validate.access_tier_u32()?;
            let plan = validate.plan_name().map(str::to_owned);
            state.console_tiers.put(user_id, tier, plan.clone());
            Some(ConsolePlan {
                access_tier: tier,
                plan_display_name: plan,
            })
        }
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "Console tier 查询失败；降级到本地 plan_tier");
            None
        }
    }
}

/// 当前用户的模型/功能档位。
pub async fn plan_tier(state: &AppState, principal: &Principal) -> u32 {
    if let Some(plan) = console_plan(state, &principal.user_id).await {
        return plan.access_tier;
    }
    roostbot_identity::plan_tier(state.stores.user.as_ref(), principal).await
}

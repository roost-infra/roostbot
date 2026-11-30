//! 鉴权提取器：实现已移到 `roostbot-identity`，这里只保留 API 的错误映射。
//!
//! 路由继续 `use crate::auth::Principal`；身份边界（JWKS 验签、`org_id` /
//! `roles` 声明、dev 占位模式）都在 platform crate，见其 crate 文档与 #232。
//! API 层只负责把 [`AuthError`] 翻成统一的 401 `{detail: {message}}`。

pub use roostbot_identity::{AuthError, OptionalPrincipal, Principal, bearer_from_headers};

use crate::error::ApiError;

/// 当前用户的套餐等级（issue #234）。
///
/// 优先 Console `access_tier`（带 TTL 缓存），失败/未配置时降级到本地
/// `users.plan_tier`。所有模型锁定与功能门禁都走这一个入口，避免出现
/// "模型按 Console 锁、配额按本地档"的两套真相。
pub async fn plan_tier(state: &crate::state::AppState, principal: &Principal) -> u32 {
    crate::tier::plan_tier(state, principal).await
}

impl From<AuthError> for ApiError {
    fn from(err: AuthError) -> Self {
        Self::Unauthorized(err.detail().to_owned())
    }
}

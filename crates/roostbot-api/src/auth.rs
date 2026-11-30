//! 鉴权提取器：实现已移到 `roostbot-identity`，这里只保留 API 的错误映射。
//!
//! 路由继续 `use crate::auth::Principal`；身份边界（JWKS 验签、`org_id` /
//! `roles` 声明、dev 占位模式）都在 platform crate，见其 crate 文档与 #232。
//! API 层只负责把 [`AuthError`] 翻成统一的 401 `{detail: {message}}`。

pub use roostbot_identity::{
    AuthError, OptionalPrincipal, Principal, bearer_from_headers, plan_tier,
};

use crate::error::ApiError;

impl From<AuthError> for ApiError {
    fn from(err: AuthError) -> Self {
        Self::Unauthorized(err.detail().to_owned())
    }
}

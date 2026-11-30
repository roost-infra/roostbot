//! 鉴权提取器：实现已移到 `roostbot-identity`，这里只保留 API 的错误映射。
//!
//! 路由继续 `use crate::auth::Principal`；身份边界在 platform crate。

pub use roostbot_identity::{
    AuthError, OptionalPrincipal, Principal, bearer_from_headers, plan_tier,
};

use crate::error::ApiError;

impl From<AuthError> for ApiError {
    fn from(err: AuthError) -> Self {
        Self::Unauthorized(err.detail().to_owned())
    }
}

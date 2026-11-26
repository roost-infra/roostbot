//! 鉴权提取器。
//!
//! 现在只做**形状**：从 `Authorization: Bearer` 拿到主体。
//! 真正的 JWT 校验（JWKS / 受众 / 时钟容差）在接入 `jsonwebtoken` 后补上，
//! 见 `docs/adr/0004-auth.md` 的待办。dev 模式接受任意非空 token，仅为本地开发方便。

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;

use crate::ApiError;

#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: String,
}

impl<S> FromRequestParts<S> for Principal
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();

        let token = header
            .strip_prefix("Bearer ")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ApiError::Unauthorized("缺少 Bearer 凭据".to_owned()))?;

        // TODO(auth): 校验签名、aud、exp；失败返回 401 且 detail 与 Python 版一致。
        // 目前用 token 派出一个稳定 id，方便本地联调与测试。
        let user_id = format!("user-{}", &token[..token.len().min(12)]);
        Ok(Self { user_id })
    }
}

/// 当前用户的套餐等级。
///
/// v1 **固定 0**：还没有套餐/订阅表，所有 tier 0 模型对所有人开放。
/// 将来接套餐表时**只改这里**（从 JWT claim 或 `users.plan_tier` 读），
/// `GET /v1/models` 与发消息的 locked 校验都从这里取值。
#[must_use]
pub const fn plan_tier(_principal: &Principal) -> u32 {
    0
}

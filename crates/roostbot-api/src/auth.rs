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

fn bearer_token(parts: &Parts) -> Option<&str> {
    parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn principal_of(token: &str) -> Principal {
    // TODO(auth): 校验签名、aud、exp；失败返回 401 且 detail 与 Python 版一致。
    // 目前用 token 派出一个稳定 id，方便本地联调与测试。
    Principal {
        user_id: format!("user-{}", &token[..token.len().min(12)]),
    }
}

impl<S> FromRequestParts<S> for Principal
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let token = bearer_token(parts)
            .ok_or_else(|| ApiError::Unauthorized("缺少 Bearer 凭据".to_owned()))?;
        Ok(principal_of(token))
    }
}

/// 可选的 Bearer：没有 token 时**不拒绝**，交给 handler 决定。
///
/// 用于"要么 Bearer、要么 file-grant token"的端点（`GET /files/read?token=`）：
/// 分享链接被浏览器直接打开时没有 `Authorization` 头，不能先被提取器挡掉。
#[derive(Debug, Clone)]
pub struct OptionalPrincipal(pub Option<Principal>);

impl<S> FromRequestParts<S> for OptionalPrincipal
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(bearer_token(parts).map(principal_of)))
    }
}

/// 当前用户的套餐等级。
///
/// **从 `users.plan_tier` 读**（批次 2 的接线点）：`GET /v1/models` 的
/// `locked` 与发消息的模型校验都从这里取值，用户 tier 一升级立刻生效。
///
/// 查询失败或用户不存在都按 **0**（免费）处理：读接口不该因为一次数据库抖动
/// 把所有人挡在付费模型外面；失败会留下一条 warn 日志。
pub async fn plan_tier(users: &dyn roostbot_store::UserStore, principal: &Principal) -> u32 {
    match users.get(&principal.user_id).await {
        Ok(Some(user)) => user.plan_tier,
        Ok(None) => 0,
        Err(err) => {
            tracing::warn!(
                user_id = %principal.user_id,
                error = %err,
                "套餐等级读取失败，按 tier 0 处理"
            );
            0
        }
    }
}

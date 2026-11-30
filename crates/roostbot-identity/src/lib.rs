//! 身份与租户边界。
//!
//! 现在只做**形状**：从 `Authorization: Bearer` 拿到主体。
//! 真正的 JWT 校验（JWKS / 受众 / 时钟容差）在接入 `jsonwebtoken` 后补上，
//! 见 `docs/adr/0004-auth.md` 的待办。dev 模式接受任意非空 token，仅为本地开发方便。

use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// 鉴权失败。API 层把它映射成自己的 `ApiError`；这里自带 401 响应，
/// 因为 Axum 的 `FromRequestParts::Rejection` 必须实现 `IntoResponse`。
#[derive(Debug)]
pub enum AuthError {
    MissingBearer(String),
}

impl AuthError {
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::MissingBearer(detail) => detail,
        }
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": { "message": self.detail() } })),
        )
            .into_response()
    }
}

#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: String,
}

/// 从请求头里取 `Authorization: Bearer <token>`。
///
/// 抽出来给"不走用户 Bearer、但要认一次性 token"的端点复用（PTC 控制面回连）。
pub fn bearer_from_headers(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn bearer_token(parts: &Parts) -> Option<&str> {
    bearer_from_headers(&parts.headers)
}

/// 本地联调开关：`ROOSTBOT_DEV_NO_AUTH=1` 时允许**不带 Bearer**，主体固定为 `user-dev`。
///
/// 为什么不是一个"dev 模式自动放行"：`ROOSTBOT_ENV` 的默认值就是 dev，自动放行会让
/// 所有既有的 401 断言与真实部署的边界一起失效。显式开关意味着**只有你主动打开它**
/// 才有匿名入口，而且它在生产环境仍可用（运维不该靠 env 名字保护鉴权）。
fn dev_anonymous() -> Option<Principal> {
    let enabled = std::env::var("ROOSTBOT_DEV_NO_AUTH")
        .map(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    enabled.then(|| Principal {
        user_id: "user-dev".to_owned(),
    })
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
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let Some(token) = bearer_token(parts) else {
            return dev_anonymous()
                .ok_or_else(|| AuthError::MissingBearer("缺少 Bearer 凭据".to_owned()));
        };
        Ok(principal_of(token))
    }
}

/// 可选的 Bearer：没有 token 时**不拒绝**，交给 handler 决定。
#[derive(Debug, Clone)]
pub struct OptionalPrincipal(pub Option<Principal>);

impl<S> FromRequestParts<S> for OptionalPrincipal
where
    S: Send + Sync,
{
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(token) = bearer_token(parts) {
            return Ok(Self(Some(principal_of(token))));
        }
        Ok(Self(dev_anonymous()))
    }
}

/// 当前用户的套餐等级。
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

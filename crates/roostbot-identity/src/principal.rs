//! `Principal` 与 Axum 提取器。
//!
//! 三种模式（见 [`crate::config`]）：
//!
//! - **严格**：配置了 JWKS（`SUPABASE_URL` / `ROOSTBOT_JWKS_URL`）时校验签名与
//!   `iss` / `aud` / `exp`，`sub` 作为 `user_id`，自定义 claim 带出 `org_id` / `roles`；
//! - **占位**：未配置 JWKS 的 dev / OSS 模式，任意非空 Bearer 映射成
//!   `user-<token 前缀>`（契约测试依赖这个形状，保持不变）；
//! - **fail closed**：`ROOSTBOT_ENV=prod` 却没配置 JWKS，或配置残缺：拒绝所有 Bearer。
//!
//! 匿名入口只有显式 `ROOSTBOT_DEV_NO_AUTH=1`，且在 prod 下被忽略。

use axum::Json;
use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::config::{AuthMode, auth_mode, deployment_is_prod, dev_no_auth_enabled};
use crate::jwt::VerifiedClaims;

/// 鉴权失败。API 层把它映射成自己的 `ApiError`；这里自带 401 响应，
/// 因为 Axum 的 `FromRequestParts::Rejection` 必须实现 `IntoResponse`。
#[derive(Debug)]
pub enum AuthError {
    MissingBearer(String),
    /// 有 Bearer，但校验失败（签名 / iss / aud / exp / 未知 kid）。
    Invalid(String),
}

impl AuthError {
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::MissingBearer(detail) | Self::Invalid(detail) => detail,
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

/// 当前请求的主体。
///
/// `org_id` / `roles` 来自 JWT 自定义 claim（顶层，或 Supabase 服务端可写的
/// `app_metadata`；不读用户可写的 `user_metadata`）。未配置 org 时是 `None`：
/// OSS / 单用户部署行为不变，按 `user_id` 隔离。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub user_id: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
}

impl Principal {
    /// 只有用户 id 的主体（`org_id = None`、无角色）。内部调用/测试构造用。
    #[must_use]
    pub fn new(user_id: impl Into<String>) -> Self {
        Self {
            user_id: user_id.into(),
            org_id: None,
            roles: Vec::new(),
        }
    }

    /// 是否带某个应用角色（`owner` / `admin` / `member`；未知角色原样保留）。
    #[must_use]
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|candidate| candidate == role)
    }

    fn from_verified(claims: VerifiedClaims) -> Self {
        Self {
            user_id: claims.user_id,
            org_id: claims.org_id,
            roles: claims.roles,
        }
    }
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
/// 显式开关意味着只有主动打开才有匿名入口；`ROOSTBOT_ENV=prod` 时忽略它
/// （生产不接受匿名，见 ADR 0024 对"DEV_NO_AUTH 在生产也能放行"的批评）。
fn dev_anonymous_with(enabled: bool, production: bool) -> Option<Principal> {
    if !enabled || production {
        return None;
    }
    Some(Principal::new("user-dev"))
}

fn dev_anonymous() -> Option<Principal> {
    dev_anonymous_with(dev_no_auth_enabled(), deployment_is_prod())
}

/// 未配置 JWKS 时的占位解析：把 token 前缀派生成稳定用户 id。
///
/// 保留 #258 之前的既有语义（契约测试断言 `user-alice-token` 这类 id）。
fn placeholder_principal(token: &str) -> Principal {
    // `get` 而不是切片：即使拿到非 ASCII 字节也不会 panic（HeaderValue 通常
    // 已挡住，但占位路径不该有 panic 面）。ASCII 下与旧实现逐字一致。
    let prefix = token.get(..token.len().min(12)).unwrap_or(token);
    Principal::new(format!("user-{prefix}"))
}

async fn principal_from_token(token: &str) -> Result<Principal, AuthError> {
    match auth_mode() {
        AuthMode::Placeholder => Ok(placeholder_principal(token)),
        AuthMode::Verify(verifier) => match verifier.verify(token).await {
            Ok(claims) => Ok(Principal::from_verified(claims)),
            Err(err) => {
                // 细节只进日志：401 响应不区分"签名错 / 过期 / 未知 kid"。
                tracing::debug!(error = %err, "Bearer 校验失败");
                Err(AuthError::Invalid("无效的 Bearer 凭据".to_owned()))
            }
        },
        AuthMode::Misconfigured(reason) => {
            // 初始化时已经 error 过一次，这里不再逐请求刷日志。
            tracing::debug!(reason = %reason, "鉴权未配置，拒绝 Bearer");
            Err(AuthError::Invalid("服务端鉴权未配置".to_owned()))
        }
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
        principal_from_token(token).await
    }
}

/// 可选的 Bearer：没有 token 时**不拒绝**，交给 handler 决定。
///
/// 带 token 时与 [`Principal`] 走同一套校验：无效凭据照样 401，
/// 不会静默降级成匿名（否则过期令牌会变成"看起来没登录"）。
#[derive(Debug, Clone)]
pub struct OptionalPrincipal(pub Option<Principal>);

impl<S> FromRequestParts<S> for OptionalPrincipal
where
    S: Send + Sync,
{
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(token) = bearer_token(parts) {
            return Ok(Self(Some(principal_from_token(token).await?)));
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

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    use super::{AuthError, Principal, dev_anonymous_with, placeholder_principal};

    #[test]
    fn placeholder_ids_keep_the_legacy_shape() {
        assert_eq!(
            placeholder_principal("alice-token").user_id,
            "user-alice-token"
        );
        assert_eq!(
            placeholder_principal("token-longer-than-twelve").user_id,
            "user-token-longer",
            "占位 id 只取前 12 个字符，与旧实现一致"
        );
        assert_eq!(placeholder_principal("alice-token").org_id, None);
        assert!(placeholder_principal("alice-token").roles.is_empty());
    }

    #[test]
    fn anonymous_requires_explicit_dev_switch_and_not_prod() {
        let principal = dev_anonymous_with(true, false).expect("dev 下显式开关生效");
        assert_eq!(principal.user_id, "user-dev");
        assert!(dev_anonymous_with(false, false).is_none(), "默认不匿名");
        assert!(
            dev_anonymous_with(true, true).is_none(),
            "prod 下忽略 ROOSTBOT_DEV_NO_AUTH"
        );
    }

    #[test]
    fn has_role_matches_exact_names() {
        let principal = Principal {
            user_id: "user-1".to_owned(),
            org_id: Some("org-1".to_owned()),
            roles: vec!["owner".to_owned(), "member".to_owned()],
        };
        assert!(principal.has_role("owner"));
        assert!(principal.has_role("member"));
        assert!(!principal.has_role("admin"));
    }

    #[tokio::test]
    async fn unauthorized_body_keeps_detail_message_shape() {
        let response = AuthError::MissingBearer("缺少 Bearer 凭据".to_owned()).into_response();
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        let body = to_bytes(response.into_body(), 1024)
            .await
            .expect("读取 401 响应体");
        let parsed: Value = serde_json::from_slice(&body).expect("401 是 JSON");
        assert_eq!(
            parsed,
            json!({ "detail": { "message": "缺少 Bearer 凭据" } })
        );
    }
}

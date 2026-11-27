//! `/api/auth/*` 别名（P0.2）：前端（dsalpha）调的是平台服务的这三条路径，
//! 自托管实例也要答得上，否则登录后的模型页 / 设置页会 404。
//!
//! | 路径 | 处理 |
//! |---|---|
//! | `GET /api/auth/models` | 与 `GET /api/v1/models` **同一个 handler**（平台视角的空名单，见下） |
//! | `POST /api/auth/invitations/redeem` | 本部署没有邀请码体系 → 501 + 明确 message |
//! | `POST /api/auth/connected-apps/revoke-all` | 与 `/api/v1/…` 同一个 handler，真的断开所有连接账号 |
//!
//! 两条"原来没有 /api/v1 对应物"的路径同时注册了 `/api/v1/…` 孪生：它们本来就
//! 该是同一份逻辑，分成两处写才会漂。`/api/auth/models` **不**复用 `/api/v1/models`
//! 的响应形状——前端要的是 `PlatformModelsResponse`
//! （`{model_tier, byok_providers, oauth_providers}`），见 [`platform_models`]。
//!
//! ## 诚实边界
//!
//! 本部署**没有平台订阅分级**：`users.plan_tier` 是本机目录的访问档，不是平台
//! 权益。所以 `model_tier` 恒为 `0`，`byok_providers` / `oauth_providers` 为空
//! ——不拿本地 key 去冒充"平台已授权"。前端的 `usePlatformModels` 只在
//! `isPlatformMode` 为真时调用这里，OSS 模式根本不会调。

use axum::Json;
use axum::extract::State;
use axum::http::Method;
use axum::routing::{get, post};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::integration::IntegrationError;
use crate::integrations::connected_apps as service;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    // 平台模型权益：形状是 PlatformModelsResponse，不是 ModelsResponse。
    route(Method::GET, "/api/auth/models", || get(platform_models)),
    // 邀请码：自托管实例没有邀请体系（平台服务才发码）。
    route(Method::POST, "/api/auth/invitations/redeem", || {
        post(redeem_invitation)
    }),
    // 与 v1 孪生同 handler。
    route(Method::POST, "/api/v1/invitations/redeem", || {
        post(redeem_invitation)
    }),
    route(Method::POST, "/api/auth/connected-apps/revoke-all", || {
        post(revoke_all_connected_apps)
    }),
    route(Method::POST, "/api/v1/connected-apps/revoke-all", || {
        post(revoke_all_connected_apps)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/auth/models` —— 平台视角的模型权益。
///
/// 没有平台分级就不编：`model_tier: 0`；平台侧的 BYOK / OAuth 名单为空
/// （本地 key 由前端自己从 `/api/v1/keys` 合，`augmentPlatformWithLocal`）。
pub async fn platform_models(State(_state): State<AppState>, _principal: Principal) -> Json<Value> {
    Json(json!({
        "model_tier": 0,
        "byok_providers": [],
        "oauth_providers": [],
    }))
}

/// `POST /api/auth/invitations/redeem`（与 `/api/v1/invitations/redeem` 同体）。
///
/// 501 是**诚实的"本部署不提供"**，不是 404/409 的伪造业务结论：前端会把
/// 未知失败归为通用错误，而不是"邀请码无效 / 已过期"。
pub async fn redeem_invitation(
    State(_state): State<AppState>,
    _principal: Principal,
) -> Result<Json<Value>, ApiError> {
    Err(ApiError::not_implemented_with(json!({
        "code": "invitations_unsupported",
        "message": "此部署没有邀请码体系：邀请由平台服务发放，自托管实例不兑换邀请码。",
    })))
}

/// `POST /api/auth/connected-apps/revoke-all`（与 v1 孪生同 handler）。
pub async fn revoke_all_connected_apps(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, IntegrationError> {
    Ok(Json(service::revoke_all(&state, &principal.user_id).await?))
}

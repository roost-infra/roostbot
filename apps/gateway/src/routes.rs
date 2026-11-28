//! 网关的 HTTP 面：只有健康检查与三条内部路由（ADR 0023）。
//!
//! **不做反代**：这里没有 SSE、模型流、工具输出、工作区文件的转发路由。网关
//! 只在起回合 / 拉起 computer 时被调一次，发一张短时 grant。

use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use roostbot_grant::{GrantRequest, GrantResponse, IntrospectRequest, IntrospectResponse};
use serde_json::json;

use crate::error::GatewayError;
use crate::grants;
use crate::state::GatewayState;

/// 组装路由。健康检查不鉴权（compose 的健康检查用它）；内部路由要服务令牌。
pub fn router(state: GatewayState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/internal/v1/grants", post(issue_grant))
        .route("/internal/v1/grants/introspect", post(introspect))
        .with_state(state)
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok", "service": "roostbot-gateway" }))
}

async fn issue_grant(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<GrantRequest>,
) -> Result<Json<GrantResponse>, GatewayError> {
    authorize(&state, &headers)?;
    Ok(Json(grants::issue(&state, request).await?))
}

async fn introspect(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    Json(request): Json<IntrospectRequest>,
) -> Result<Json<IntrospectResponse>, GatewayError> {
    authorize(&state, &headers)?;
    Ok(Json(grants::introspect(&state, &request.token)))
}

/// 内部服务令牌（ADR 0004）：`Authorization: Bearer <ROOSTBOT_SERVICE_TOKEN>`。
///
/// 定长比较，不因为第一个不同字符提前返回；错误只回 401，不回"差在哪"。
fn authorize(state: &GatewayState, headers: &HeaderMap) -> Result<(), GatewayError> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or(GatewayError::Unauthorized)?;
    if constant_time_eq(presented.as_bytes(), state.config.service_token.as_bytes()) {
        Ok(())
    } else {
        Err(GatewayError::Unauthorized)
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

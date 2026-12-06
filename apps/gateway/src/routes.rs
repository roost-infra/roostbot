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
use tracing::Instrument;

use crate::error::GatewayError;
use crate::grants;
use crate::state::GatewayState;

/// 组装路由。健康检查不鉴权（compose 的健康检查用它）；内部路由要服务令牌。
pub fn router(state: GatewayState) -> Router {
    // RED 中间件：与 api 同一个实现（`MatchedPath` 模板做 route label，真实 id 不进
    // label）。网关只有三条路由，仍值得有请求量 / 延迟 / 状态码，否则网关出问题时
    // 只能从 api 的日志反推。
    let telemetry = state.telemetry.clone();
    Router::new()
        .route("/health", get(health))
        .route("/internal/v1/grants", post(issue_grant))
        .route("/internal/v1/grants/introspect", post(introspect))
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            telemetry,
            roostbot_telemetry_otlp::http::track,
        ))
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
    // 业务 span：`http.request → gateway.issue_grant → gateway.vault → db.query`
    // （见 docs/design/observability.md §8）。真实 id 只进 span 字段，不进 metric label。
    let span = tracing::info_span!(
        "gateway.issue_grant",
        user_id = %request.user_id,
        bot_id = request.bot_id.as_deref().unwrap_or(""),
        workspace_id = request.workspace_id.as_deref().unwrap_or(""),
        run_id = request.run_id.as_deref().unwrap_or(""),
        computer_id = request.computer_id.as_deref().unwrap_or(""),
    );
    let response = grants::issue(&state, request).instrument(span).await?;
    Ok(Json(response))
}

/// 校验 grant（`POST /internal/v1/grants/introspect`）。
///
/// 服务令牌已经过了 [`authorize`]；token 本身是凭据，**不进 span 字段**。
#[tracing::instrument(name = "gateway.introspect", skip_all)]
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

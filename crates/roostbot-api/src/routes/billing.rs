//! 计费查询（批次 12b，1 条）：`GET /api/v1/billing/roost`。
//!
//! **只查 Console**：不建计费表、订单表，不处理支付回调，不缓存、不算账
//! （Console 是钱包/订单/套餐权益的唯一真相）。
//! - `ROOSTBOT_CONSOLE_BASE_URL` 未配置 → **503 `console_unconfigured`**
//!   （不回空账单、不回 0：那是两件不同的事）；
//! - 配了 → `GET {base}/api/auth/validate`（#234 的 Console validate；**不再**
//!   转发同名的 `/api/v1/billing/roost`），把上游的**状态码与响应体原样**返回
//!   （含上游 4xx/5xx——那是上游对这次查询的回答，不是本服务的故障）；
//! - 上游不可达 / 超时 → 502 `console_unavailable`。
//!
//! 透传的头只有 `Content-Type` 与 `Retry-After`（429 时前端据此退避）；
//! `Set-Cookie` 之类的头不跟着上：console 与本服务不同源，转发它没有语义。
//!
//! 成功（2xx）且响应体是 validate 形状时，额外把 Console 字段映射成前端
//! `RoostBilling` 的名字（`enabled` / `available` / `plan` / `remaining_credits` …），
//! **原字段全部保留**，所以旧的 validate 消费方不受影响。其它形状与上游 4xx/5xx
//! 仍逐字节透传。映射成功时把 `access_tier` 写进进程内 tier 缓存（#234），
//! 模型锁定随之切换；缓存未命中 / 过期时其它已认证请求会先用各自的 Bearer
//! 刷新一次（见 [`crate::tier`]），只有 Console 未配置或刷新失败才回退本地
//! `users.plan_tier`。
//!
//! 凭据：把调用方的 `Authorization` 原样带给 Console（与行情代理对私有接口的
//! 做法一致）。Console 地址由运维配置，属于同一信任域；本服务不存储任何计费凭据。
//! 用户 → 组织的 resolve 在 Console 侧完成（#232），本服务只透传 401/403。
//!
//! 支付下单/轮询走部署层（nginx）的 `/console-api/` 同源代理，直接到 Console；
//! 本服务没有对应路由，也不接收支付回调。

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::billing::BillingError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use roostbot_billing::{BillingClientError, ConsoleBillingClient};

/// 计费查询路径。tier 刷新中间件据此跳过这条路由：它自己会把 validate 的
/// `access_tier` 写进缓存，进 handler 前不要再打一次 Console。
pub const PATH: &str = "/api/v1/billing/roost";

pub const ROUTES: &[Route] = &[route(Method::GET, PATH, || get(roost_billing))];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/billing/roost`
pub async fn roost_billing(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
) -> Result<Response, BillingError> {
    let Some(base) = state.integrations.console_base_url.as_deref() else {
        return Err(BillingError::Unconfigured);
    };
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let upstream = ConsoleBillingClient::new(base)
        .fetch_validate(authorization)
        .await
        .map_err(|err| match err {
            BillingClientError::Unconfigured => BillingError::Unconfigured,
            BillingClientError::Unavailable(message) => BillingError::Unavailable(message),
        })?;

    // validate 形状才映射（并刷新 tier 缓存）；其它 2xx 形状保持逐字节透传，
    // 既有消费方与契约测试都不受影响。
    let mapped = upstream
        .status
        .is_success()
        .then(|| map_validate(&upstream.body, &principal.user_id, &state.tiers))
        .flatten();
    let was_mapped = mapped.is_some();
    let body = mapped.map_or_else(|| Body::from(upstream.body), Body::from);

    let mut response = Response::new(body);
    *response.status_mut() = upstream.status;
    if let Some(content_type) = upstream.content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    } else if was_mapped {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    if let Some(retry_after) = upstream.retry_after {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, retry_after);
    }
    Ok(response)
}

/// 把 Console validate 的响应体映射成前端 `RoostBilling` 字段。
///
/// 只有带 `access_tier` 的对象才认作 validate（其它形状返回 `None` 走原样透传）。
/// 原字段全部保留，新增 / 覆盖的是前端真正读取的别名：
/// `plan_display_name → plan`、`quota.{remaining,credit,used}_credits` 提升到顶层。
/// `access_tier` 同时写入进程内缓存，模型锁定立即按 Console 的档位计算。
fn map_validate(body: &[u8], user_id: &str, tiers: &crate::tier::TierCache) -> Option<Vec<u8>> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object()?;
    let access_tier = object.get("access_tier")?.as_i64()?;
    let plan = object
        .get("plan_display_name")
        .and_then(Value::as_str)
        .filter(|plan| !plan.is_empty())
        .map_or(Value::Null, |plan| json!(plan));
    let quota = object.get("quota").and_then(Value::as_object);

    tiers.record(user_id, access_tier);

    let mut mapped = object.clone();
    mapped.insert("enabled".to_owned(), json!(true));
    mapped.insert("available".to_owned(), json!(true));
    mapped.insert("plan".to_owned(), plan);
    mapped.insert("access_tier".to_owned(), json!(access_tier));
    for field in [
        "remaining_credits",
        "credit_limit",
        "used_credits",
        "allowed",
    ] {
        let value = quota.and_then(|quota| quota.get(field)).cloned();
        mapped.insert(field.to_owned(), value.unwrap_or(Value::Null));
    }
    serde_json::to_vec(&Value::Object(mapped)).ok()
}

/// 测试用：映射后的对象（避免每个断言都自己解析字节）。
#[cfg(test)]
fn mapped_object(
    body: &[u8],
    user_id: &str,
    tiers: &crate::tier::TierCache,
) -> Option<serde_json::Map<String, Value>> {
    let bytes = map_validate(body, user_id, tiers)?;
    match serde_json::from_slice(&bytes).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_validate_fields_without_dropping_the_originals() {
        let cache = crate::tier::TierCache::new();
        let body = br#"{
            "access_tier": 2,
            "plan_display_name": "dsalpha_pro",
            "scopes": ["workspace:always_on"],
            "quota": {
                "allowed": true,
                "remaining_credits": 1234.5,
                "credit_limit": 38000.0,
                "used_credits": 100.5
            }
        }"#;
        let mapped = mapped_object(body, "user-a", &cache).expect("validate 形状应被映射");

        assert_eq!(mapped["enabled"], json!(true));
        assert_eq!(mapped["available"], json!(true));
        assert_eq!(mapped["plan"], json!("dsalpha_pro"));
        assert_eq!(mapped["access_tier"], json!(2));
        assert_eq!(mapped["remaining_credits"], json!(1234.5));
        assert_eq!(mapped["credit_limit"], json!(38000.0));
        assert_eq!(mapped["used_credits"], json!(100.5));
        assert_eq!(mapped["allowed"], json!(true));
        // 原字段保留：旧消费方仍能读到 validate 的形状。
        assert_eq!(mapped["plan_display_name"], json!("dsalpha_pro"));
        assert_eq!(mapped["quota"]["reserved_credits"], Value::Null);
        assert_eq!(cache.get("user-a"), Some(2));
    }

    #[test]
    fn missing_quota_maps_to_nulls_not_zero() {
        let cache = crate::tier::TierCache::new();
        let mapped = mapped_object(
            br#"{"access_tier":0,"plan_display_name":"dsalpha_free"}"#,
            "user-a",
            &cache,
        )
        .expect("validate 形状");
        for field in [
            "remaining_credits",
            "credit_limit",
            "used_credits",
            "allowed",
        ] {
            assert_eq!(mapped[field], Value::Null, "{field} 不能伪造为 0");
        }
    }

    #[test]
    fn non_validate_bodies_are_not_mapped() {
        let cache = crate::tier::TierCache::new();
        assert!(
            map_validate(br#"{"balance":12.5,"currency":"USD"}"#, "user-a", &cache).is_none(),
            "非 validate 形状必须原样透传"
        );
        assert_eq!(cache.get("user-a"), None);
    }

    #[test]
    fn console_no_product_tier_locks_everything() {
        let cache = crate::tier::TierCache::new();
        let mapped = mapped_object(
            br#"{"access_tier":-1,"plan_display_name":"","quota":{"allowed":false}}"#,
            "user-a",
            &cache,
        )
        .expect("validate 形状");
        assert_eq!(mapped["plan"], Value::Null, "空计划名不能伪造成 Free");
        assert_eq!(cache.get("user-a"), Some(0));
    }
}

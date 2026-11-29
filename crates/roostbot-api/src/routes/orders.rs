//! 订单尝试账本（只读，issue #201）。
//!
//! - `GET /api/v1/orders`：当前用户的一页，新的在前；支持 `vendor` / `mode` /
//!   `status`（可重复）/ `asset_class` 过滤与 keyset 游标；
//! - `GET /api/v1/orders/{attempt_id}`：当前用户的一条。
//!
//! **只读本人数据**：列表在 SQL / 内存查询里带 `user_id`；详情对别人的行回
//! 403（前端把它当"不是你的"终态），不存在回 404。没有写接口——账本由交易
//! 链路写入，这个模块只投影。
//!
//! 分页契约对齐前端 `useOrders`：响应 `{items, next_cursor}`，`next_cursor`
//! 原样回传即可取下一页，`null` 表示到底。

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::Method;
use axum::routing::get;
use serde_json::json;
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use roostbot_store::{OrderPage, OrderQuery};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/orders", || get(list_orders)),
    route(Method::GET, "/api/v1/orders/{attempt_id}", || {
        get(get_order)
    }),
];

#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 列表的默认 / 最大页大小。前端固定请求 50；上限挡住一次拉全库。
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

/// 手动解析查询串：`status` 是**可重复**的（前端把状态组展开成多个
/// `?status=…`），而 `Query<Vec<_>>` 对单值 / 重复值的兼容性依赖默认
/// deserializer，契约测试里曾直接把 `?status=filled` 变成 400。
fn parse_query(raw: Option<&str>) -> HashMap<String, Vec<String>> {
    let mut params: HashMap<String, Vec<String>> = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        params
            .entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    params
}

fn first(params: &HashMap<String, Vec<String>>, key: &str) -> Option<String> {
    params.get(key).and_then(|values| values.first()).cloned()
}

fn store_unavailable(err: roostbot_store::StoreError) -> ApiError {
    tracing::error!(error = %err, "订单账本读取失败");
    ApiError::service_unavailable_with(json!({
        "code": "order_store_unavailable",
        "message": "订单账本暂时不可用",
    }))
}

/// `GET /api/v1/orders`
pub async fn list_orders(
    State(state): State<AppState>,
    principal: Principal,
    RawQuery(raw): RawQuery,
) -> Result<Json<OrderPage>, ApiError> {
    let params = parse_query(raw.as_deref());
    let cursor = match first(&params, "cursor") {
        Some(raw) => Some(Uuid::parse_str(&raw).map_err(|_| {
            ApiError::bad_request_with(json!({
                "code": "invalid_cursor",
                "message": "cursor 不是合法的订单尝试 id",
            }))
        })?),
        None => None,
    };
    let limit = match first(&params, "limit") {
        Some(raw) => raw.parse::<usize>().map_err(|_| {
            ApiError::bad_request_with(json!({
                "code": "invalid_limit",
                "message": "limit 必须是整数",
            }))
        })?,
        None => DEFAULT_LIMIT,
    }
    .clamp(1, MAX_LIMIT);
    let store_query = OrderQuery {
        vendor: first(&params, "vendor"),
        mode: first(&params, "mode"),
        statuses: params.get("status").cloned().unwrap_or_default(),
        asset_class: first(&params, "asset_class"),
        cursor,
        limit,
    };
    let page = state
        .stores
        .order
        .list(&principal.user_id, &store_query)
        .await
        .map_err(store_unavailable)?;
    Ok(Json(page))
}

/// `GET /api/v1/orders/{attempt_id}`
pub async fn get_order(
    State(state): State<AppState>,
    principal: Principal,
    Path(attempt_id): Path<String>,
) -> Result<Json<roostbot_store::OrderAttempt>, ApiError> {
    let attempt_id = Uuid::parse_str(&attempt_id).map_err(|_| order_not_found(&attempt_id))?;
    let Some(attempt) = state
        .stores
        .order
        .find(attempt_id)
        .await
        .map_err(store_unavailable)?
    else {
        return Err(order_not_found(&attempt_id.to_string()));
    };
    if attempt.user_id != principal.user_id {
        return Err(ApiError::forbidden_with(json!({
            "code": "order_forbidden",
            "message": "这条订单不属于当前用户",
        })));
    }
    Ok(Json(attempt))
}

fn order_not_found(attempt_id: &str) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "order_not_found",
        "attempt_id": attempt_id,
    }))
}

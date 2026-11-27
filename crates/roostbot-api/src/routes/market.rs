//! Bot 市场代理（批次 8a）：`/api/v1/market/*` 4 条。
//!
//! 与 `market-data` 共用同一条代理链路（转发 + 缓存 + 退避），差别只在语义：
//! - 列表 / 详情是公开读，短缓存；
//! - `install` 与 `me/installs` **按用户隔离**，不缓存，并把 `Authorization`
//!   原样透传给上游（上游据此决定"谁装了什么"）。
//!
//! 未配置上游时统一 503 `market_unconfigured`。

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{HeaderMap, Method, header};
use axum::response::Response;
use axum::routing::{get, post};

use crate::auth::Principal;
use crate::error::market::MarketError;
use crate::market::{Forward, Shape, encode_segment, proxy, ttl};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/market/bots", || get(list_bots)),
    route(Method::GET, "/api/v1/market/bots/{slug}", || get(get_bot)),
    route(Method::POST, "/api/v1/market/bots/{slug}/install", || {
        post(install_bot)
    }),
    route(Method::GET, "/api/v1/market/me/installs", || {
        get(my_installs)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 透传给上游的凭据；没有就不发（不伪造服务端 token）。
fn authorization(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

async fn list_bots(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market/bots".to_owned();
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: Some(ttl::MARKETPLACE),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

async fn get_bot(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!("/api/v1/market/bots/{}", encode_segment(&slug));
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: Some(ttl::MARKETPLACE),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

/// 安装是写操作：**不缓存**，也不请求上游的幂等缓存命中路径。
async fn install_bot(
    State(state): State<AppState>,
    AxumPath(slug): AxumPath<String>,
    _principal: Principal,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Result<Response, MarketError> {
    let path = format!("/api/v1/market/bots/{}/install", encode_segment(&slug));
    proxy::forward(
        &state,
        Forward {
            method: Method::POST,
            path: &path,
            query: query.as_deref(),
            body: Some(body),
            ttl: None,
            authorization: authorization(&headers),
            shape: Shape::Envelope,
        },
    )
    .await
}

/// 我的安装列表按用户隔离：不缓存，凭据透传。
async fn my_installs(
    State(state): State<AppState>,
    _principal: Principal,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market/me/installs".to_owned();
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: None,
            authorization: authorization(&headers),
            shape: Shape::Envelope,
        },
    )
    .await
}

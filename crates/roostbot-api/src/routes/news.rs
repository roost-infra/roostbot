//! 新闻代理（批次 8a）：`/api/v1/news` 2 条。
//!
//! 同 `market-data`：上游由 `ROOSTBOT_MARKET_BASE_URL` 指定，未配置时 503
//! `market_unconfigured`；成功响应进缓存，过期后只能以 `stale: true` 降级返回。
//!
//! 新闻与行情共用上游/缓存/退避是刻意的：它们都是"外部只读数据"，拆两套
//! 只会让限流与 stale 语义各写一遍。

use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;

use crate::error::market::MarketError;
use crate::market::{Forward, Shape, encode_segment, proxy, ttl};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/news", || get(list_news)),
    route(Method::GET, "/api/v1/news/{article_id}", || {
        get(get_article)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

async fn list_news(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/news".to_owned();
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: Some(ttl::NEWS),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

async fn get_article(
    State(state): State<AppState>,
    AxumPath(article_id): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!("/api/v1/news/{}", encode_segment(&article_id));
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: Some(ttl::FUNDAMENTAL),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

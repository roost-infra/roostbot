//! 行情数据代理（批次 8a）：`/api/v1/market-data/*` 13 条 + 本层状态 1 条。
//!
//! **本模块不拥有行情数据**：读接口按配置选数据源——
//! 配了 `ROOSTBOT_MARKET_BASE_URL` 就转发上游并缓存；没配且原生数据源未禁用
//! （`ROOSTBOT_MARKET_DISABLED` 不是 `1`）就走 `roostbot-market`（东方财富）；
//! 两者都没有才统一 503 `market_unconfigured`，绝不返回空数组或伪造数据。
//!
//! 面板接口（`overview` / `analyst-data`）也有原生实现：报价来自 push2，
//! 公司资料 / 关键财务 / 机构评级来自东财美股 F10（只覆盖美股）；数据源没有
//! 的接口返回 501 + 稳定 code（见 `crate::market::native`）。
//!
//! 形状与语义见 `docs/contracts/market-data.md` 与 `docs/design/market-data.md`：
//! - 数据响应统一信封 `{data, as_of, stale, source}`；
//! - 缓存未过期 → 不访问上游；过期 → 仍可用于 `stale: true` 降级；
//! - 上游 429 → 按 `Retry-After` 退避，退避窗口内不再打上游。

use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{get, post};

use crate::error::market::MarketError;
use crate::market::{Forward, Shape, encode_segment, proxy, ttl};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/market-data/bars/{instrument}", || {
        get(bars)
    }),
    route(
        Method::GET,
        "/api/v1/market-data/daily/indexes/{symbol}",
        || get(daily_index),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/details/indexes/{symbol}",
        || get(details_index),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/details/stocks/{symbol}",
        || get(details_stock),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/daily/stocks/{symbol}",
        || get(daily_stock),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/intraday/indexes/{symbol}",
        || get(intraday_index),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/intraday/stocks/{symbol}",
        || get(intraday_stock),
    ),
    route(Method::GET, "/api/v1/market-data/market-status", || {
        get(market_status)
    }),
    route(Method::GET, "/api/v1/market-data/search/stocks", || {
        get(search_stocks)
    }),
    route(Method::GET, "/api/v1/market-data/snapshots/indexes", || {
        get(snapshot_indexes)
    }),
    route(Method::GET, "/api/v1/market-data/snapshots/stocks", || {
        get(snapshot_stocks)
    }),
    route(
        Method::GET,
        "/api/v1/market-data/snapshots/stocks/{symbol}",
        || get(snapshot_stock),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/stocks/{symbol}/analyst-data",
        || get(analyst_data),
    ),
    route(
        Method::GET,
        "/api/v1/market-data/stocks/{symbol}/overview",
        || get(overview),
    ),
    route(Method::POST, "/api/v1/market-data/stocks/names", || {
        post(stock_names)
    }),
    // 本层状态：只回显"本实例最近观察到的上游状态"，不代理、不缓存。
    route(Method::GET, "/api/v1/market-data/status", || get(status)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

async fn get_data(
    state: &AppState,
    path: String,
    query: Option<String>,
    ttl: Option<Duration>,
) -> Result<Response, MarketError> {
    // 配了上游 → 原有代理（行为不变）；没配且原生未禁用 → 东方财富。
    if state.settings.market_base_url.is_none() {
        return crate::market::native::forward(state, &path, query.as_deref()).await;
    }
    proxy::forward(
        state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl,
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

async fn bars(
    State(state): State<AppState>,
    AxumPath(instrument): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!("/api/v1/market-data/bars/{}", encode_segment(&instrument));
    get_data(&state, path, query, Some(ttl::INTRADAY)).await
}

async fn daily_index(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/daily/indexes/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::DAILY)).await
}

async fn daily_stock(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/daily/stocks/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::DAILY)).await
}

async fn details_index(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/details/indexes/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::SNAPSHOT)).await
}

async fn details_stock(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/details/stocks/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::SNAPSHOT)).await
}

async fn intraday_index(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/intraday/indexes/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::INTRADAY)).await
}

async fn intraday_stock(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/intraday/stocks/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::INTRADAY)).await
}

async fn market_status(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/market-status".to_owned();
    get_data(&state, path, query, Some(ttl::MARKET_STATUS)).await
}

async fn search_stocks(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/search/stocks".to_owned();
    get_data(&state, path, query, Some(ttl::INTRADAY)).await
}

async fn snapshot_indexes(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/snapshots/indexes".to_owned();
    get_data(&state, path, query, Some(ttl::SNAPSHOT)).await
}

async fn snapshot_stocks(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/snapshots/stocks".to_owned();
    get_data(&state, path, query, Some(ttl::SNAPSHOT)).await
}

async fn snapshot_stock(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/snapshots/stocks/{}",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::SNAPSHOT)).await
}

async fn analyst_data(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/stocks/{}/analyst-data",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::FUNDAMENTAL)).await
}

async fn overview(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let path = format!(
        "/api/v1/market-data/stocks/{}/overview",
        encode_segment(&symbol)
    );
    get_data(&state, path, query, Some(ttl::FUNDAMENTAL)).await
}

/// `POST /stocks/names`：读接口但用 POST（批量 symbol），缓存键包含请求体摘要。
async fn stock_names(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/stocks/names".to_owned();
    if state.settings.market_base_url.is_none() {
        return crate::market::native::names(&state, &body).await;
    }
    proxy::forward(
        &state,
        Forward {
            method: Method::POST,
            path: &path,
            query: query.as_deref(),
            body: Some(body),
            ttl: Some(ttl::NAMES),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
}

async fn status(State(state): State<AppState>) -> Response {
    if state.settings.market_base_url.is_some() || !crate::market::native_available(&state) {
        proxy::status(&state).await
    } else {
        crate::market::native::status(&state).await
    }
}

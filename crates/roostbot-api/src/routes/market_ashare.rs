//! A 股看板的聚合端点：`GET /api/v1/market-data/ashare/*`（ADR 0019 / #157）。
//!
//! 四条端点都是"一次请求聚合"，不让前端为每个 widget 扇出几十次上游：
//!
//! | 路径 | 数据 |
//! |---|---|
//! | `/ashare/breadth` | 全市场涨跌家数、涨跌停、分布桶、市场温度 |
//! | `/ashare/rank?field=&order=&limit=` | 涨跌幅 / 量比 / 换手率 / 振幅榜 |
//! | `/ashare/sectors?kind=industry\|concept` | 行业 / 概念板块热力 |
//! | `/ashare/volume-surge?days=&limit=` | 放量榜（快照 + 日线均量） |
//!
//! ## 取数
//!
//! 数据源是东财 `push2` 的 `clist`（全市场 / 板块列表），由
//! [`roostbot_market`] 的 provider 负责请求、分页、缓存与 stale 降级；本层只做
//! **参数校验 + HTTP 形状**，不自己拼上游 URL，也不缓存第二份数据。
//!
//! 配了 `ROOSTBOT_MARKET_BASE_URL` 的部署走代理层（与 `/daily/*`、指标端点
//! 同一条链路）：上游实现同名路径即可，缓存 / 429 退避 / stale 降级都复用
//! 代理层。没配上游就走原生 provider（生产默认是东财源链）。
//!
//! ## 形状
//!
//! 四个端点都返回**扁平对象**（`{as_of, stale, source, …}`），不套
//! `{data, …}` 信封：这些聚合结果本身就是前端读的对象。`as_of` 是数据时间
//! （RFC 3339、UTC），`stale: true` 表示这是上游失败后的过期缓存，前端必须把
//! 它和 `as_of` 一起显示，不能把旧数据当新数据。
//!
//! 上游失败且**没有**可用的 stale 缓存时返回 5xx（503 未配置 / 502 上游不可用
//! / 429 限流），前端画错误态并给重试——不返回"空数组"冒充"今天没有行情"。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::Value;

use roostbot_market::{RankField, RankOrder, SectorKind};

use crate::error::ApiError;
use crate::error::market::MarketError;
use crate::market::{Forward, Shape, native, proxy, ttl};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

/// 排行默认条数。
const DEFAULT_RANK_LIMIT: usize = 20;
/// 排行上限。
const MAX_RANK_LIMIT: usize = 100;
/// 板块默认条数。
const DEFAULT_SECTOR_LIMIT: usize = 50;
/// 板块上限。
const MAX_SECTOR_LIMIT: usize = 100;
/// 放量榜默认回看天数。
const DEFAULT_SURGE_DAYS: u32 = 5;
/// 放量榜回看天数上限。
const MAX_SURGE_DAYS: u32 = 30;
/// 放量榜默认条数。
const DEFAULT_SURGE_LIMIT: usize = 20;
/// 放量榜上限。
const MAX_SURGE_LIMIT: usize = 50;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/market-data/ashare/breadth", || {
        get(breadth)
    }),
    route(Method::GET, "/api/v1/market-data/ashare/rank", || get(rank)),
    route(Method::GET, "/api/v1/market-data/ashare/sectors", || {
        get(sectors)
    }),
    route(
        Method::GET,
        "/api/v1/market-data/ashare/volume-surge",
        || get(volume_surge),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 查询参数全部按 `Option<String>` 收，再自己解析：非法值由本层统一报
/// 400 `bad_request`（axum 默认的拒绝格式与 `error.rs` 不一致）。
#[derive(Debug, Default, Deserialize)]
struct RankQuery {
    field: Option<String>,
    order: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SectorsQuery {
    kind: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SurgeQuery {
    days: Option<String>,
    limit: Option<String>,
}

async fn breadth(State(state): State<AppState>) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/ashare/breadth";
    if let Some(response) = forwarded(&state, path, None).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_breadth()
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

async fn rank(
    State(state): State<AppState>,
    Query(query): Query<RankQuery>,
) -> Result<Response, MarketError> {
    let field = match query.field.as_deref().map(str::trim) {
        None | Some("") => RankField::Change,
        Some(raw) => RankField::parse(raw).ok_or_else(|| {
            invalid(format!(
                "field 只接受 change / volume_ratio / turnover / amplitude，收到 `{raw}`"
            ))
        })?,
    };
    let order = match query.order.as_deref().map(str::trim) {
        None | Some("") => RankOrder::Desc,
        Some(raw) => RankOrder::parse(raw)
            .ok_or_else(|| invalid(format!("order 只接受 desc / asc，收到 `{raw}`")))?,
    };
    let limit = parse_limit(
        query.limit.as_deref(),
        DEFAULT_RANK_LIMIT,
        MAX_RANK_LIMIT,
        "limit",
    )?;
    let path = "/api/v1/market-data/ashare/rank";
    let query = format!(
        "field={}&order={}&limit={limit}",
        field.as_str(),
        order.as_str()
    );
    if let Some(response) = forwarded(&state, path, Some(&query)).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_rank(field, order, limit)
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

async fn sectors(
    State(state): State<AppState>,
    Query(query): Query<SectorsQuery>,
) -> Result<Response, MarketError> {
    let kind = match query.kind.as_deref().map(str::trim) {
        None | Some("") => SectorKind::Industry,
        Some(raw) => SectorKind::parse(raw)
            .ok_or_else(|| invalid(format!("kind 只接受 industry / concept，收到 `{raw}`")))?,
    };
    let limit = parse_limit(
        query.limit.as_deref(),
        DEFAULT_SECTOR_LIMIT,
        MAX_SECTOR_LIMIT,
        "limit",
    )?;
    let path = "/api/v1/market-data/ashare/sectors";
    let query = format!("kind={}&limit={limit}", kind.as_str());
    if let Some(response) = forwarded(&state, path, Some(&query)).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_sectors(kind, limit)
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

async fn volume_surge(
    State(state): State<AppState>,
    Query(query): Query<SurgeQuery>,
) -> Result<Response, MarketError> {
    let days = parse_days(query.days.as_deref())?;
    let limit = parse_limit(
        query.limit.as_deref(),
        DEFAULT_SURGE_LIMIT,
        MAX_SURGE_LIMIT,
        "limit",
    )?;
    let path = "/api/v1/market-data/ashare/volume-surge";
    let query = format!("days={days}&limit={limit}");
    if let Some(response) = forwarded(&state, path, Some(&query)).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_volume_surge(days, limit)
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

/// 配了上游时转发（与指标端点同一取舍），返回 `None` 表示走原生 provider。
async fn forwarded(
    state: &AppState,
    path: &str,
    query: Option<&str>,
) -> Result<Option<Response>, MarketError> {
    if state.settings.market_base_url.is_none() {
        return Ok(None);
    }
    proxy::forward(
        state,
        Forward {
            method: Method::GET,
            path,
            query,
            body: None,
            ttl: Some(ttl::ASHARE),
            authorization: None,
            shape: Shape::Envelope,
        },
    )
    .await
    .map(Some)
}

fn provider(
    state: &AppState,
) -> Result<&std::sync::Arc<dyn roostbot_market::MarketProvider>, MarketError> {
    state
        .market_provider
        .as_ref()
        .ok_or(MarketError::Unconfigured)
}

/// 200 + JSON；`stale: true` 补 `Warning: 110`（与 `/market-data/*` 同一约定）。
fn respond(body: Value) -> Response {
    let stale = body.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let mut response = (StatusCode::OK, Json(body)).into_response();
    if stale {
        response.headers_mut().insert(
            header::WARNING,
            HeaderValue::from_static("110 - \"Response is stale\""),
        );
    }
    response
}

/// `days=`：默认 5；非数字 / 0 / 超上限 → 400（不静默夹到边界）。
fn parse_days(raw: Option<&str>) -> Result<u32, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(DEFAULT_SURGE_DAYS);
    };
    let days = raw.trim().parse::<u32>().map_err(|_| {
        invalid(format!(
            "days 必须是 1..={MAX_SURGE_DAYS} 的整数，收到 `{raw}`"
        ))
    })?;
    if days == 0 || days > MAX_SURGE_DAYS {
        return Err(invalid(format!(
            "days 必须是 1..={MAX_SURGE_DAYS} 的整数，收到 `{days}`"
        )));
    }
    Ok(days)
}

fn parse_limit(
    raw: Option<&str>,
    default: usize,
    max: usize,
    key: &str,
) -> Result<usize, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(default);
    };
    let limit = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| invalid(format!("{key} 必须是 1..={max} 的整数，收到 `{raw}`")))?;
    if limit == 0 || limit > max {
        return Err(invalid(format!(
            "{key} 必须是 1..={max} 的整数，收到 `{limit}`"
        )));
    }
    Ok(limit)
}

/// 400 + `code: bad_request`（错误只从 `error.rs` 的出口出，handler 不拼状态码）。
fn invalid(message: impl Into<String>) -> MarketError {
    MarketError::Api(ApiError::bad_request_with(serde_json::json!({
        "code": "bad_request",
        "message": message.into(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_defaults_match_the_contract() {
        let query = RankQuery::default();
        assert!(query.field.is_none());
        assert_eq!(DEFAULT_RANK_LIMIT, 20);
        assert_eq!(MAX_RANK_LIMIT, 100);
        assert_eq!(
            parse_limit(None, DEFAULT_RANK_LIMIT, MAX_RANK_LIMIT, "limit").expect("默认 limit"),
            20
        );
        assert_eq!(
            parse_limit(Some("100"), DEFAULT_RANK_LIMIT, MAX_RANK_LIMIT, "limit")
                .expect("上限 limit"),
            100
        );
    }

    #[test]
    fn unknown_enums_are_400_instead_of_falling_back() {
        assert!(RankField::parse("open_interest").is_none());
        assert!(RankOrder::parse("sideways").is_none());
        assert!(SectorKind::parse("region").is_none());
    }

    #[test]
    fn out_of_range_limits_and_days_are_400() {
        assert_eq!(
            parse_limit(Some("0"), DEFAULT_RANK_LIMIT, MAX_RANK_LIMIT, "limit")
                .expect_err("0 非法")
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(parse_limit(Some("101"), DEFAULT_RANK_LIMIT, MAX_RANK_LIMIT, "limit").is_err());
        assert!(parse_limit(Some("abc"), DEFAULT_RANK_LIMIT, MAX_RANK_LIMIT, "limit").is_err());
        assert_eq!(parse_days(None).expect("默认 days"), 5);
        assert_eq!(parse_days(Some("5")).expect("合法 days"), 5);
        assert!(parse_days(Some("0")).is_err());
        assert!(parse_days(Some("31")).is_err());
        assert!(parse_days(Some("no")).is_err());
    }

    #[test]
    fn stale_bodies_carry_the_warning_header() {
        let response = respond(serde_json::json!({
            "as_of": "2026-11-29T01:31:02Z",
            "stale": true,
            "up": 1,
        }));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::WARNING)
                .and_then(|value| value.to_str().ok()),
            Some("110 - \"Response is stale\"")
        );

        let fresh = respond(serde_json::json!({ "stale": false }));
        assert!(fresh.headers().get(header::WARNING).is_none());
    }
}

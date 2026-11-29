//! A 股看板的聚合端点：`GET /api/v1/market-data/ashare/*`（ADR 0019 / #157、
//! ADR 0030 / #173）。
//!
//! 八条端点都是"一次请求聚合"，不让前端为每个 widget 扇出几十次上游：
//!
//! | 路径 | 数据 |
//! |---|---|
//! | `/ashare/breadth` | 全市场涨跌家数、涨跌停、分布桶、市场温度 |
//! | `/ashare/rank?field=&order=&limit=` | 涨跌幅 / 量比 / 换手率 / 振幅榜 |
//! | `/ashare/sectors?kind=industry\|concept` | 行业 / 概念板块热力 |
//! | `/ashare/volume-surge?days=&limit=` | 放量榜（快照 + 日线均量） |
//! | `/ashare/limit-pools?kind=&date=` | 涨停 / 跌停 / 炸板池（实时写穿历史；显式 date 只读本地） |
//! | `/ashare/unusual?type=&limit=` | 盘口异动（最新 N 条，可按类型过滤） |
//! | `/ashare/sentiment` | 当日情绪指标 + 最近 20 日趋势（四个池子实时算） |
//! | `/ashare/combo-risk?symbols=&days=&weights=&benchmark=` | 组合风险（波动 / 回撤 / Sharpe / Beta / 集中度 / 相关矩阵） |
//!
//! 后三条是 ADR 0030（#173）的 P1-A：数据源从 push2 的 clist 换成 push2ex 的池子 /
//! 异动接口；历史池子上游**不提供**（只给当天），只能来自本地 PG
//! （迁移 `0049_market_limit_pools.sql`）。三条端点同样是扁平对象。
//!
//! `combo-risk` 的统计口径在 [`roostbot_market::combo_risk`]，5 分钟缓存
//! （日线一天最多变一次）；对齐后历史不足 60 个交易日 → 422
//! `insufficient_history`（参数本身非法仍是 400）。
//!
//! ## 取数
//!
//! P0 的四条来自东财 `push2` 的 `clist`（全市场 / 板块列表）；P1-A 的三条来自
//! `push2ex`（池子 / 盘口异动，ADR 0030）。都由 [`roostbot_market`] 的 provider
//! 负责请求、分页、缓存与 stale 降级；本层只做**参数校验 + HTTP 形状**，
//! 不自己拼上游 URL，也不缓存第二份数据（池子历史例外：那是本地 PG 的事实，
//! 由 `MarketStore` 读写）。
//!
//! 配了 `ROOSTBOT_MARKET_BASE_URL` 的部署走代理层（与 `/daily/*`、指标端点
//! 同一条链路）：上游实现同名路径即可，缓存 / 429 退避 / stale 降级都复用
//! 代理层。没配上游就走原生 provider（生产默认是东财源链）。
//!
//! ## 形状
//!
//! 八条端点都返回**扁平对象**（`{as_of, stale, source, …}`），不套
//! `{data, …}` 信封：这些聚合结果本身就是前端读的对象。`as_of` 是数据时间
//! （RFC 3339；P1-A 的池子 / 情绪带 `+08:00` 交易所时区），`stale: true` 表示
//! 这是上游失败后的过期缓存，前端必须把它和 `as_of` 一起显示，不能把旧数据
//! 当新数据。
//!
//! 上游失败且**没有**可用的 stale 缓存时返回 5xx（503 未配置 / 502 上游不可用
//! / 429 限流），前端画错误态并给重试——不返回"空数组"冒充"今天没有行情"。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use roostbot_market::combo_risk;
use roostbot_market::{
    DEFAULT_UNUSUAL_LIMIT, LimitPoolKind, MAX_UNUSUAL_LIMIT, RankField, RankOrder, SectorKind,
    UnusualKind,
};
use roostbot_store::{LimitPoolRow, SentimentRow};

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
/// 情绪趋势保留的交易日数（ADR 0030 §2.3）。
const SENTIMENT_TREND_DAYS: usize = 20;
/// A 股交易时区（UTC+8，无夏令时）。
const ASHARE_UTC_OFFSET_SECS: i32 = 8 * 60 * 60;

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
    route(
        Method::GET,
        "/api/v1/market-data/ashare/limit-pools",
        || get(limit_pools),
    ),
    route(Method::GET, "/api/v1/market-data/ashare/unusual", || {
        get(unusual)
    }),
    route(Method::GET, "/api/v1/market-data/ashare/sentiment", || {
        get(sentiment)
    }),
    route(Method::GET, "/api/v1/market-data/ashare/combo-risk", || {
        get(combo_risk_handler)
    }),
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

#[derive(Debug, Default, Deserialize)]
struct LimitPoolsQuery {
    kind: Option<String>,
    date: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct UnusualQuery {
    /// `type=` 在 Rust 里是关键字，serde 重命名。
    #[serde(rename = "type")]
    types: Option<String>,
    limit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ComboRiskQuery {
    symbols: Option<String>,
    weights: Option<String>,
    /// 主参数；ADR 0019 的旧写法 `window=` 作为别名。
    days: Option<String>,
    window: Option<String>,
    benchmark: Option<String>,
}

/// 校验并归一化后的组合风险请求。
#[derive(Debug, Clone, PartialEq)]
struct ComboRiskParams {
    symbols: Vec<String>,
    /// 归一化权重（和 = 1）。
    weights: Vec<f64>,
    /// 请求是否显式给了 `weights`（转发上游时保持原始意图）。
    weights_given: bool,
    days: u32,
    benchmark: String,
}

async fn breadth(State(state): State<AppState>) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/ashare/breadth";
    if let Some(response) = forwarded(&state, path, None, ttl::ASHARE).await? {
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
    if let Some(response) = forwarded(&state, path, Some(&query), ttl::ASHARE).await? {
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
    if let Some(response) = forwarded(&state, path, Some(&query), ttl::ASHARE).await? {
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
    if let Some(response) = forwarded(&state, path, Some(&query), ttl::ASHARE).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_volume_surge(days, limit)
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

async fn combo_risk_handler(
    State(state): State<AppState>,
    Query(query): Query<ComboRiskQuery>,
) -> Result<Response, MarketError> {
    let params = parse_combo_risk(&query)?;
    let path = "/api/v1/market-data/ashare/combo-risk";
    let mut pairs = vec![
        format!("symbols={}", params.symbols.join(",")),
        format!("days={}", params.days),
    ];
    if params.weights_given {
        let weights: Vec<String> = params
            .weights
            .iter()
            .map(|weight| format!("{weight}"))
            .collect();
        pairs.push(format!("weights={}", weights.join(",")));
    }
    pairs.push(format!("benchmark={}", params.benchmark));
    let query = pairs.join("&");
    if let Some(response) = forwarded(&state, path, Some(&query), ttl::COMBO_RISK).await? {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_combo_risk(
            &params.symbols,
            &params.weights,
            params.days,
            &params.benchmark,
        )
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

// ------------------------------------------------------------ push2ex（ADR 0030）

/// `GET /ashare/limit-pools?kind=up|down|broken&date=YYYY-MM-DD`。
///
/// - `kind` 缺省 `up`，未知值 400；
/// - `date` **缺省 = 实时**：打 provider，按响应 `date` + kind 整组写穿 PG；
/// - `date` **显式 = 只读本地历史**（上游不给历史）：未来日期 400，无行 404
///   `pool_history_unavailable`（不拿空数组冒充"那天没有涨停"）。
async fn limit_pools(
    State(state): State<AppState>,
    Query(query): Query<LimitPoolsQuery>,
) -> Result<Response, MarketError> {
    let kind = parse_pool_kind(query.kind.as_deref())?;
    let date = parse_query_date(query.date.as_deref())?;
    let forwarded_query = match date {
        Some(date) => format!("kind={}&date={date}", kind.as_str()),
        None => format!("kind={}", kind.as_str()),
    };
    let path = "/api/v1/market-data/ashare/limit-pools";
    if let Some(response) =
        forwarded(&state, path, Some(&forwarded_query), ttl::ASHARE_INTRADAY).await?
    {
        return Ok(response);
    }
    match date {
        Some(date) => pool_history(&state, kind, date).await,
        None => live_pool(&state, kind).await,
    }
}

/// 实时池子：provider 取数 → 写穿历史 → 返回上游形状。
///
/// 写穿失败**不影响读**（`warn` 后照常返回实时数据）：历史是增量资产，读接口的
/// 可用性优先；下次实时请求还会再写一遍。
async fn live_pool(state: &AppState, kind: LimitPoolKind) -> Result<Response, MarketError> {
    let body = provider(state)?
        .ashare_limit_pools(kind)
        .await
        .map_err(native::map_error)?;
    match pool_rows(&body, kind.as_str()) {
        Ok(rows) if !rows.is_empty() => {
            if let Err(err) = state.stores.market.replace_limit_pool_rows(&rows).await {
                tracing::warn!(
                    error = %err,
                    kind = kind.as_str(),
                    "A 股池子写穿历史失败（响应仍返回实时数据）"
                );
            }
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                detail = %err.detail_json(),
                kind = kind.as_str(),
                "A 股池子响应形状非法，跳过历史写穿"
            );
        }
    }
    Ok(respond(body))
}

/// 显式 `date`：只读本地历史；没有该 `(date, kind)` 的行 → 404。
async fn pool_history(
    state: &AppState,
    kind: LimitPoolKind,
    date: NaiveDate,
) -> Result<Response, MarketError> {
    let rows = state
        .stores
        .market
        .limit_pool_rows(kind.as_str(), date)
        .await
        .map_err(store_error)?;
    if rows.is_empty() {
        return Err(MarketError::Api(ApiError::not_found_with(json!({
            "code": "pool_history_unavailable",
            "message": format!(
                "本地没有 {date} 的 {} 池子历史（上游不提供历史日期，只能来自本服务落库）",
                kind.as_str()
            ),
        }))));
    }
    Ok(respond(pool_history_body(kind, date, &rows)))
}

/// 本地历史 → 与实时相同的扁平形状。
///
/// `source: "history"` 是诚实的来源标注；`as_of` 用数据日 15:00+08:00
/// （与 provider 对"有收盘数据"的日子给出的口径一致）。
fn pool_history_body(kind: LimitPoolKind, date: NaiveDate, rows: &[LimitPoolRow]) -> Value {
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "symbol": row.symbol,
                "name": row.name,
                "market": row.market,
                "price": row.price,
                "change_pct": row.change_pct,
                "amount": row.amount,
                "turnover_rate": row.turnover_rate,
                "float_market_cap": row.float_market_cap,
                "total_market_cap": row.total_market_cap,
                "boards": row.boards,
                "first_seal_time": row.first_seal_time,
                "last_seal_time": row.last_seal_time,
                "seal_amount": row.seal_amount,
                "broken_times": row.broken_times,
                "limit_price": row.limit_price,
                "amplitude": row.amplitude,
                "pe_ratio": row.pe_ratio,
                "industry": row.industry,
                "limit_stat": row.limit_stat,
            })
        })
        .collect();
    json!({
        "as_of": ashare_rfc3339(pool_date_as_of(date)),
        "stale": false,
        "source": "history",
        "kind": kind.as_str(),
        "date": date.to_string(),
        "requested_date": date.to_string(),
        "count": items.len(),
        "items": items,
    })
}

/// `GET /ashare/unusual?type=&limit=`：最新 N 条盘口异动。
///
/// `type` 是逗号分隔的小写 slug，缺省 = 全部 22 类；`limit` 默认 50、上限 200，
/// 非数字 / 0 / 超限 → 400。
async fn unusual(
    State(state): State<AppState>,
    Query(query): Query<UnusualQuery>,
) -> Result<Response, MarketError> {
    let kinds = parse_unusual_kinds(query.types.as_deref())?;
    let limit = parse_limit(
        query.limit.as_deref(),
        DEFAULT_UNUSUAL_LIMIT,
        MAX_UNUSUAL_LIMIT,
        "limit",
    )?;
    let forwarded_query = if kinds.is_empty() {
        format!("limit={limit}")
    } else {
        let slugs: Vec<&str> = kinds.iter().map(|kind| kind.slug()).collect();
        format!("type={}&limit={limit}", slugs.join(","))
    };
    let path = "/api/v1/market-data/ashare/unusual";
    if let Some(response) =
        forwarded(&state, path, Some(&forwarded_query), ttl::ASHARE_INTRADAY).await?
    {
        return Ok(response);
    }
    let body = provider(&state)?
        .ashare_unusual(&kinds, limit)
        .await
        .map_err(native::map_error)?;
    Ok(respond(body))
}

/// `GET /ashare/sentiment`：四个池子（涨停 / 跌停 / 炸板 / 昨日涨停）实时算，
/// 落库当日情绪行，再读回最近 20 个交易日趋势（ADR 0030 §2.3）。
///
/// 四个池子任一失败都**不返回半套数字**：有 stale 走 stale（200 + `Warning: 110`），
/// 没有就按 `MarketError` 出口返回 429 / 502 / 503 / 501。
async fn sentiment(State(state): State<AppState>) -> Result<Response, MarketError> {
    let path = "/api/v1/market-data/ashare/sentiment";
    if let Some(response) = forwarded(&state, path, None, ttl::ASHARE_INTRADAY).await? {
        return Ok(response);
    }
    let provider = provider(&state)?;
    let (up, down, broken, previous) = tokio::join!(
        provider.ashare_limit_pools(LimitPoolKind::Up),
        provider.ashare_limit_pools(LimitPoolKind::Down),
        provider.ashare_limit_pools(LimitPoolKind::Broken),
        provider.ashare_yesterday_limit_up_pool(),
    );
    let up = up.map_err(native::map_error)?;
    let down = down.map_err(native::map_error)?;
    let broken = broken.map_err(native::map_error)?;
    let previous = previous.map_err(native::map_error)?;

    let row = sentiment_row(&up, &down, &broken, &previous)?;
    state
        .stores
        .market
        .upsert_sentiment_row(&row)
        .await
        .map_err(store_error)?;
    let trend = state
        .stores
        .market
        .sentiment_row_history(SENTIMENT_TREND_DAYS)
        .await
        .map_err(store_error)?;
    Ok(respond(sentiment_body(&row, &trend)))
}

/// 按 ADR 0030 §2.3 的口径把四个池子折成一天的情绪行。
///
/// 口径写死在契约里（前端不再二次推导）：
/// - `touched_count = limit_up_count + broken_count`（两个池子对同一交易日互斥）；
/// - `seal_rate = limit_up_count / touched_count`（触板 0 家 → null）；
/// - `promotion_rate = 今日涨停池 boards>=2 家数 / 昨日涨停池家数`（无昨日池 → null）；
/// - `yesterday_limit_up_premium = 昨日池今日 zdp 均值 / 100`（无昨日池 → null）；
/// - `losing_effect = 昨日池今日 zdp<0 家数 / 昨日池家数`（无昨日池 → null）。
// 池子家数 / 连板家数都是小整数，转 f64 只用于比率；f64 精度足够（与仓库其它
// 观察值口径一致）。
#[allow(clippy::cast_precision_loss)]
fn sentiment_row(
    up: &Value,
    down: &Value,
    broken: &Value,
    previous: &Value,
) -> Result<SentimentRow, MarketError> {
    let pool_date = pool_date(up)?;
    let up_items = pool_items(up)?;
    let down_items = pool_items(down)?;
    let broken_items = pool_items(broken)?;
    let previous_items = pool_items(previous)?;

    let limit_up_count = i32::try_from(up_items.len()).unwrap_or(i32::MAX);
    let limit_down_count = i32::try_from(down_items.len()).unwrap_or(i32::MAX);
    let broken_count = i32::try_from(broken_items.len()).unwrap_or(i32::MAX);
    let touched_count = limit_up_count.saturating_add(broken_count);

    // 涨停池 `boards` = 连板数；缺字段按 1 板（首板）处理，不改变"池里有这只"的事实。
    let boards: Vec<i32> = up_items
        .iter()
        .map(|item| item.boards.unwrap_or(1).max(1))
        .collect();
    let max_boards = boards.iter().copied().max().unwrap_or(0);
    let mut distribution: std::collections::BTreeMap<i32, i32> = std::collections::BTreeMap::new();
    for boards in &boards {
        *distribution.entry(*boards).or_insert(0) += 1;
    }
    let board_distribution = Value::Array(
        distribution
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(boards, count)| json!({ "boards": boards, "count": count }))
            .collect(),
    );

    let seal_rate = if touched_count == 0 {
        None
    } else {
        Some(round4(f64::from(limit_up_count) / f64::from(touched_count)))
    };

    let yesterday_count = i32::try_from(previous_items.len()).ok();
    let promotion_rate = match yesterday_count {
        Some(count) if count > 0 => {
            let promoted = boards.iter().filter(|boards| **boards >= 2).count();
            Some(round4(promoted as f64 / f64::from(count)))
        }
        _ => None,
    };

    let previous_changes: Vec<f64> = previous_items
        .iter()
        .filter_map(|item| item.change_pct)
        .collect();
    let yesterday_limit_up_premium = if previous_changes.is_empty() {
        None
    } else {
        let mean = previous_changes.iter().sum::<f64>() / previous_changes.len() as f64;
        Some(round4(mean / 100.0))
    };
    let losing_effect = match yesterday_count {
        Some(count) if count > 0 => {
            let losing = previous_items
                .iter()
                .filter(|item| item.change_pct.is_some_and(|zdp| zdp < 0.0))
                .count();
            Some(round4(losing as f64 / f64::from(count)))
        }
        _ => None,
    };
    // 空池 = "没有昨日数据"（上游 data=null / 空池），三个派生指标都落 null，不补 0。
    let yesterday_limit_up_count = yesterday_count.filter(|count| *count > 0);

    let bodies = [up, down, broken, previous];
    Ok(SentimentRow {
        pool_date,
        limit_up_count,
        limit_down_count,
        broken_count,
        touched_count,
        max_boards,
        board_distribution,
        seal_rate,
        promotion_rate,
        yesterday_limit_up_premium,
        losing_effect,
        yesterday_limit_up_count,
        as_of: aggregate_as_of(&bodies)?,
        stale: aggregate_stale(&bodies),
        source: aggregate_source(&bodies),
        computed_at: Utc::now(),
    })
}

/// 情绪行 → HTTP 扁平形状（含 `trend`，按 `pool_date` 升序）。
fn sentiment_body(row: &SentimentRow, trend: &[SentimentRow]) -> Value {
    let trend: Vec<Value> = trend.iter().map(trend_entry).collect();
    json!({
        "as_of": ashare_rfc3339(row.as_of),
        "stale": row.stale,
        "source": row.source,
        "date": row.pool_date.to_string(),
        "limit_up_count": row.limit_up_count,
        "limit_down_count": row.limit_down_count,
        "broken_count": row.broken_count,
        "touched_count": row.touched_count,
        "max_boards": row.max_boards,
        "board_distribution": row.board_distribution,
        "seal_rate": row.seal_rate,
        "promotion_rate": row.promotion_rate,
        "yesterday_limit_up_premium": row.yesterday_limit_up_premium,
        "losing_effect": row.losing_effect,
        "yesterday_limit_up_count": row.yesterday_limit_up_count,
        "trend": trend,
    })
}

fn trend_entry(row: &SentimentRow) -> Value {
    json!({
        "date": row.pool_date.to_string(),
        "limit_up_count": row.limit_up_count,
        "limit_down_count": row.limit_down_count,
        "broken_count": row.broken_count,
        "max_boards": row.max_boards,
        "seal_rate": row.seal_rate,
        "promotion_rate": row.promotion_rate,
        "yesterday_limit_up_premium": row.yesterday_limit_up_premium,
        "losing_effect": row.losing_effect,
    })
}

/// 池子响应 → 历史行（写出前把上游 `Value` 折成 store 行；失败由调用方决定是否致命）。
fn pool_rows(body: &Value, kind: &str) -> Result<Vec<LimitPoolRow>, MarketError> {
    let pool_date = pool_date(body)?;
    let items = pool_items(body)?;
    let captured_at = Utc::now();
    Ok(items
        .into_iter()
        .map(|item| LimitPoolRow {
            pool_date,
            kind: kind.to_owned(),
            symbol: item.symbol,
            name: item.name,
            market: item.market,
            price: item.price,
            change_pct: item.change_pct,
            amount: item.amount,
            turnover_rate: item.turnover_rate,
            float_market_cap: item.float_market_cap,
            total_market_cap: item.total_market_cap,
            boards: item.boards,
            first_seal_time: item.first_seal_time,
            last_seal_time: item.last_seal_time,
            seal_amount: item.seal_amount,
            broken_times: item.broken_times,
            limit_price: item.limit_price,
            amplitude: item.amplitude,
            pe_ratio: item.pe_ratio,
            industry: item.industry,
            limit_stat: item.limit_stat,
            captured_at,
        })
        .collect())
}

/// ADR 2.1 的池子成员（三种 kind 的字段并集；缺的字段是 `null`，不补 0）。
#[derive(Debug, Deserialize)]
struct PoolItem {
    symbol: String,
    name: String,
    #[serde(default)]
    market: Option<i16>,
    #[serde(default)]
    price: Option<f64>,
    #[serde(default)]
    change_pct: Option<f64>,
    #[serde(default)]
    amount: Option<f64>,
    #[serde(default)]
    turnover_rate: Option<f64>,
    #[serde(default)]
    float_market_cap: Option<f64>,
    #[serde(default)]
    total_market_cap: Option<f64>,
    #[serde(default)]
    boards: Option<i32>,
    #[serde(default)]
    first_seal_time: Option<String>,
    #[serde(default)]
    last_seal_time: Option<String>,
    #[serde(default)]
    seal_amount: Option<f64>,
    #[serde(default)]
    broken_times: Option<i32>,
    #[serde(default)]
    limit_price: Option<f64>,
    #[serde(default)]
    amplitude: Option<f64>,
    #[serde(default)]
    pe_ratio: Option<f64>,
    #[serde(default)]
    industry: Option<String>,
    #[serde(default)]
    limit_stat: Option<Value>,
}

fn pool_items(body: &Value) -> Result<Vec<PoolItem>, MarketError> {
    let items = body
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_upstream("池子响应缺少 items 数组"))?;
    items
        .iter()
        .map(|item| {
            serde_json::from_value(item.clone())
                .map_err(|err| invalid_upstream(format!("池子 items 形状非法：{err}")))
        })
        .collect()
}

fn pool_date(body: &Value) -> Result<NaiveDate, MarketError> {
    let raw = body
        .get("date")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_upstream("池子响应缺少 date"))?;
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| invalid_upstream(format!("池子响应的 date 不是 YYYY-MM-DD：`{raw}`")))
}

/// 四个池子的 `stale` 取并集：任一降级，整组数字都必须标 stale（不能混着当新数据）。
fn aggregate_stale(bodies: &[&Value]) -> bool {
    bodies
        .iter()
        .any(|body| body.get("stale").and_then(Value::as_bool).unwrap_or(false))
}

/// 四个池子的 `as_of` 取**最早**的那个：整组数字不会比最旧的一份更新。
fn aggregate_as_of(bodies: &[&Value]) -> Result<DateTime<Utc>, MarketError> {
    let mut earliest: Option<DateTime<Utc>> = None;
    for body in bodies {
        let raw = body
            .get("as_of")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_upstream("池子响应缺少 as_of"))?;
        let parsed = DateTime::parse_from_rfc3339(raw)
            .map_err(|_| invalid_upstream(format!("池子响应的 as_of 不是 RFC 3339：`{raw}`")))?
            .with_timezone(&Utc);
        earliest = Some(earliest.map_or(parsed, |earliest| earliest.min(parsed)));
    }
    earliest.ok_or_else(|| invalid_upstream("情绪指标缺少池子响应"))
}

/// 四个池子的 `source`：一致就用它，不一致标 `mixed`（不挑一个冒充）。
fn aggregate_source(bodies: &[&Value]) -> String {
    let mut sources = bodies
        .iter()
        .filter_map(|body| body.get("source").and_then(Value::as_str));
    let Some(first) = sources.next() else {
        return "mixed".to_owned();
    };
    if sources.all(|source| source == first) {
        first.to_owned()
    } else {
        "mixed".to_owned()
    }
}

/// 400：kind 只接受 up / down / broken（`Previous` 是内部值，不在契约里）。
fn parse_pool_kind(raw: Option<&str>) -> Result<LimitPoolKind, MarketError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(LimitPoolKind::Up),
        Some(raw) => LimitPoolKind::parse(raw)
            .ok_or_else(|| invalid(format!("kind 只接受 up / down / broken，收到 `{raw}`"))),
    }
}

/// `date=`：缺省 = 实时（`Ok(None)`）；非法格式 / 未来日期 → 400。
fn parse_query_date(raw: Option<&str>) -> Result<Option<NaiveDate>, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    let raw = raw.trim();
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| invalid(format!("date 必须是 YYYY-MM-DD，收到 `{raw}`")))?;
    let today = today_ashare();
    if date > today {
        return Err(invalid(format!(
            "date 不能是未来日期（今天 {today}），收到 `{date}`"
        )));
    }
    Ok(Some(date))
}

/// `type=`：逗号分隔的小写 slug；缺省 = 全部（空 Vec）；未知 slug → 400。
fn parse_unusual_kinds(raw: Option<&str>) -> Result<Vec<UnusualKind>, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    let mut kinds = Vec::new();
    for slug in raw.split(',') {
        let slug = slug.trim();
        if slug.is_empty() {
            continue;
        }
        let kind = UnusualKind::parse(slug).ok_or_else(|| {
            invalid(format!(
                "type 只接受逗号分隔的异动 slug（如 big_buy / seal_up），收到 `{slug}`"
            ))
        })?;
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    if kinds.is_empty() {
        return Err(invalid("type 不能只含逗号或空白".to_owned()));
    }
    Ok(kinds)
}

fn ashare_tz() -> FixedOffset {
    FixedOffset::east_opt(ASHARE_UTC_OFFSET_SECS).expect("UTC+8 是合法偏移")
}

fn today_ashare() -> NaiveDate {
    Utc::now().with_timezone(&ashare_tz()).date_naive()
}

/// 数据日 → 当日 15:00+08:00（A 股收盘，也是 provider 对"已收盘"日期的 `as_of` 口径）。
fn pool_date_as_of(date: NaiveDate) -> DateTime<Utc> {
    date.and_hms_opt(15, 0, 0)
        .expect("15:00 是合法时间")
        .and_local_timezone(ashare_tz())
        .single()
        .expect("UTC+8 无夏令时歧义")
        .with_timezone(&Utc)
}

/// RFC 3339，带 `+08:00`（与 provider 的 `as_of` 同格式）。
fn ashare_rfc3339(time: DateTime<Utc>) -> String {
    time.with_timezone(&ashare_tz())
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// 4 位小数（契约里的比率统一口径）。
fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn invalid_upstream(message: impl Into<String>) -> MarketError {
    MarketError::UpstreamInvalid {
        message: message.into(),
    }
}

/// store 故障 → 500（仍是 `error.rs` 出口；历史库不可用不该被读成空数据）。
fn store_error(err: roostbot_store::MarketStoreError) -> MarketError {
    MarketError::Api(ApiError::Internal(format!("行情历史存储不可用：{err}")))
}

/// 配了上游时转发（与指标端点同一取舍），返回 `None` 表示走原生 provider。
///
/// `cache_ttl` 是代理层缓存新鲜期：`/ashare/*` 的 P0 聚合用 45s，push2ex 的
/// 池子 / 异动用 30s（ADR 0030 的前端 30s 轮询）。
async fn forwarded(
    state: &AppState,
    path: &str,
    query: Option<&str>,
    cache_ttl: std::time::Duration,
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
            ttl: Some(cache_ttl),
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

/// 解析组合风险的查询参数；非法参数一律 400，不静默夹到边界。
fn parse_combo_risk(query: &ComboRiskQuery) -> Result<ComboRiskParams, MarketError> {
    let symbols = parse_combo_symbols(query.symbols.as_deref())?;
    let days = parse_combo_days(query.days.as_deref().or(query.window.as_deref()))?;
    let raw_weights = parse_combo_weights(query.weights.as_deref(), symbols.len())?;
    let weights = match &raw_weights {
        Some(weights) => {
            let sum: f64 = weights.iter().sum();
            weights.iter().map(|weight| weight / sum).collect()
        }
        None => vec![1.0 / as_f64(symbols.len()); symbols.len()],
    };
    let benchmark = query
        .benchmark
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map_or_else(
            || combo_risk::DEFAULT_BENCHMARK.to_owned(),
            str::to_ascii_uppercase,
        );
    // symbols / benchmark 会原样拼进转发 query：只放行标的字符集，避免
    // `&` / `=` / `?` 之类改掉出站 query 的结构（本地校验与上游收到的必须一致）。
    if !valid_symbol_token(&benchmark) {
        return Err(invalid(format!(
            "benchmark 只能包含字母、数字与 . _ - ^：`{benchmark}`"
        )));
    }
    Ok(ComboRiskParams {
        symbols,
        weights,
        weights_given: raw_weights.is_some(),
        days,
        benchmark,
    })
}

/// 标的代码只允许字母、数字与 `.` `_` `-` `^`（并限制长度）：这些值会被拼进
/// 转发给上游的 query，字符集必须保证它改不了 query 结构。
fn valid_symbol_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 32
        && raw
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '^'))
}

/// `symbols=`：必填、逗号分隔、去重、最多 [`combo_risk::MAX_SYMBOLS`] 只。
fn parse_combo_symbols(raw: Option<&str>) -> Result<Vec<String>, MarketError> {
    let raw = raw
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| invalid("symbols 必填：逗号分隔的标的代码，最多 10 只"))?;
    let mut symbols = Vec::new();
    for part in raw.split(',') {
        let symbol = part.trim().to_ascii_uppercase();
        if symbol.is_empty() {
            return Err(invalid("symbols 里不能有空项"));
        }
        if !valid_symbol_token(&symbol) {
            return Err(invalid(format!(
                "symbols 只能包含字母、数字与 . _ - ^：`{symbol}`"
            )));
        }
        if symbols.contains(&symbol) {
            return Err(invalid(format!("symbols 不能重复：`{symbol}`")));
        }
        symbols.push(symbol);
    }
    if symbols.len() > combo_risk::MAX_SYMBOLS {
        return Err(invalid(format!(
            "symbols 最多 {} 只，收到 {} 只",
            combo_risk::MAX_SYMBOLS,
            symbols.len()
        )));
    }
    Ok(symbols)
}

/// `days=`（别名 `window=`）：默认 120，范围 60..=250；越界是 400。
fn parse_combo_days(raw: Option<&str>) -> Result<u32, MarketError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(combo_risk::DEFAULT_WINDOW);
    };
    let days = raw.parse::<u32>().map_err(|_| {
        invalid(format!(
            "days 必须是 {}..={} 的整数，收到 `{raw}`",
            combo_risk::MIN_WINDOW,
            combo_risk::MAX_WINDOW
        ))
    })?;
    if !(combo_risk::MIN_WINDOW..=combo_risk::MAX_WINDOW).contains(&days) {
        return Err(invalid(format!(
            "days 必须是 {}..={} 的整数，收到 `{days}`",
            combo_risk::MIN_WINDOW,
            combo_risk::MAX_WINDOW
        )));
    }
    Ok(days)
}

/// `weights=`：可选；数量必须与 symbols 一致、非负、和 > 0，否则 400。
fn parse_combo_weights(raw: Option<&str>, count: usize) -> Result<Option<Vec<f64>>, MarketError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let mut weights = Vec::new();
    for part in raw.split(',') {
        let weight = part
            .trim()
            .parse::<f64>()
            .map_err(|_| invalid(format!("weights 必须是逗号分隔的非负数，收到 `{part}`")))?;
        if !weight.is_finite() || weight < 0.0 {
            return Err(invalid(format!("weights 必须是非负数，收到 `{part}`")));
        }
        weights.push(weight);
    }
    if weights.len() != count {
        return Err(invalid(format!(
            "weights 数量（{}）必须与 symbols 数量（{count}）一致",
            weights.len()
        )));
    }
    let sum: f64 = weights.iter().sum();
    // 单项有限不代表总和有限（1e308 + 1e308 = inf）：与其归一化成 0 再让
    // compute 静默回退等权，不如把非法输入明确拒绝。
    if !sum.is_finite() {
        return Err(invalid("weights 之和必须是有限数"));
    }
    if sum <= 0.0 {
        return Err(invalid("weights 之和必须大于 0"));
    }
    Ok(Some(weights))
}

/// usize → f64；symbols 上限 10，精度损失可以忽略。
#[allow(clippy::cast_precision_loss)]
fn as_f64(value: usize) -> f64 {
    value as f64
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

    // ------------------------------------------------------------ P1-A（ADR 0030）

    fn pool(date: &str, kind: &str, items: Value) -> Value {
        serde_json::json!({
            "as_of": "2026-11-27T15:00:00+08:00",
            "stale": false,
            "source": "eastmoney",
            "kind": kind,
            "date": date,
            "requested_date": "2026-11-29",
            "count": items.as_array().map_or(0, Vec::len),
            "items": items,
        })
    }

    #[test]
    fn pool_kind_defaults_to_up_and_rejects_internal_or_unknown_values() {
        assert_eq!(parse_pool_kind(None).expect("默认 up"), LimitPoolKind::Up);
        assert_eq!(
            parse_pool_kind(Some(" ")).expect("空白默认 up"),
            LimitPoolKind::Up
        );
        for raw in ["down", "BROKEN", " Up "] {
            assert!(parse_pool_kind(Some(raw)).is_ok(), "{raw}");
        }
        for raw in ["previous", "main", "up,down"] {
            assert_eq!(
                parse_pool_kind(Some(raw))
                    .expect_err("非法 kind 必须 400")
                    .status(),
                StatusCode::BAD_REQUEST,
                "{raw}"
            );
        }
    }

    #[test]
    fn unusual_kinds_parse_comma_separated_slugs() {
        let kinds = parse_unusual_kinds(Some("big_buy, seal_up")).expect("合法 slug");
        assert_eq!(
            kinds.iter().map(|kind| kind.slug()).collect::<Vec<_>>(),
            vec!["big_buy", "seal_up"]
        );
        // 重复 slug 去重；未知 slug 400；只含逗号 400。
        assert_eq!(
            parse_unusual_kinds(Some("big_buy,big_buy"))
                .expect("重复也是合法输入")
                .len(),
            1
        );
        assert_eq!(
            parse_unusual_kinds(Some("nope"))
                .expect_err("未知 slug")
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            parse_unusual_kinds(Some(",")).expect_err("空列表").status(),
            StatusCode::BAD_REQUEST
        );
        assert!(parse_unusual_kinds(None).expect("缺省全部").is_empty());
    }

    #[test]
    fn query_date_rejects_future_and_bad_formats() {
        assert!(parse_query_date(None).expect("缺省实时").is_none());
        assert!(parse_query_date(Some(" ")).expect("空白实时").is_none());
        assert_eq!(
            parse_query_date(Some("2020-01-02")).expect("合法过去日期"),
            Some(NaiveDate::from_ymd_opt(2020, 1, 2).expect("合法日期"))
        );
        for raw in ["2020-13-01", "2020/01/02", "not-a-date"] {
            assert_eq!(
                parse_query_date(Some(raw)).expect_err("非法日期").status(),
                StatusCode::BAD_REQUEST,
                "{raw}"
            );
        }
        let future = (today_ashare() + chrono::Duration::days(2)).to_string();
        assert_eq!(
            parse_query_date(Some(&future))
                .expect_err("未来日期")
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn sentiment_rate_is_rounded_and_null_without_touched_or_yesterday() {
        let up = pool(
            "2026-11-27",
            "up",
            serde_json::json!([
                { "symbol": "000001.SZ", "name": "A", "boards": 3, "change_pct": 10.0 },
                { "symbol": "000002.SZ", "name": "B", "boards": 1, "change_pct": 5.0 },
                { "symbol": "000003.SZ", "name": "C", "boards": 1, "change_pct": 5.0 },
            ]),
        );
        let broken = pool(
            "2026-11-27",
            "broken",
            serde_json::json!([{ "symbol": "300001.SZ", "name": "D" }]),
        );
        let down = pool("2026-11-27", "down", serde_json::json!([]));
        let previous = pool(
            "2026-11-27",
            "previous",
            serde_json::json!([
                { "symbol": "600001.SH", "name": "E", "change_pct": 4.0 },
                { "symbol": "600002.SH", "name": "F", "change_pct": -2.0 },
                { "symbol": "600003.SH", "name": "G" },
            ]),
        );
        let row = sentiment_row(&up, &down, &broken, &previous).expect("情绪行");
        assert_eq!(row.limit_up_count, 3);
        assert_eq!(row.broken_count, 1);
        assert_eq!(row.touched_count, 4);
        assert_eq!(row.max_boards, 3);
        // 封板率 = 3/4；晋级率 = boards>=2 的 1 家 / 昨日池 3 家。
        assert_eq!(row.seal_rate, Some(0.75));
        assert_eq!(row.promotion_rate, Some(0.3333));
        // 均值只除以**有今日涨跌幅**的家数（缺失值不补 0）：(+4 -2) / 2 / 100 = 0.01。
        assert_eq!(row.yesterday_limit_up_premium, Some(0.01));
        // 下跌 1 / 3 家。
        assert_eq!(row.losing_effect, Some(0.3333));
        assert_eq!(row.yesterday_limit_up_count, Some(3));
        assert_eq!(
            row.board_distribution,
            serde_json::json!([{ "boards": 1, "count": 2 }, { "boards": 3, "count": 1 }])
        );

        // 触板 0 家 → seal_rate null；无昨日池 → 三个派生指标 + 家数全是 null。
        let empty = pool("2026-11-27", "up", serde_json::json!([]));
        let row = sentiment_row(
            &empty,
            &empty,
            &empty,
            &pool("2026-11-27", "previous", serde_json::json!([])),
        )
        .expect("空池情绪行");
        assert_eq!(row.seal_rate, None);
        assert_eq!(row.promotion_rate, None);
        assert_eq!(row.yesterday_limit_up_premium, None);
        assert_eq!(row.losing_effect, None);
        assert_eq!(row.yesterday_limit_up_count, None);
        assert_eq!(row.max_boards, 0);
    }

    #[test]
    fn sentiment_stale_and_as_of_are_aggregated_conservatively() {
        let mut up = pool("2026-11-27", "up", serde_json::json!([]));
        up["stale"] = serde_json::json!(true);
        up["as_of"] = serde_json::json!("2026-11-27T09:30:00+08:00");
        let down = pool("2026-11-27", "down", serde_json::json!([]));
        let mut broken = pool("2026-11-27", "broken", serde_json::json!([]));
        broken["source"] = serde_json::json!("tencent");
        let previous = pool("2026-11-27", "previous", serde_json::json!([]));
        let bodies = [&up, &down, &broken, &previous];
        assert!(aggregate_stale(&bodies), "任一 stale 整组都 stale");
        assert_eq!(
            aggregate_as_of(&bodies).expect("最早 as_of"),
            DateTime::parse_from_rfc3339("2026-11-27T09:30:00+08:00")
                .expect("固定时间")
                .with_timezone(&Utc)
        );
        assert_eq!(aggregate_source(&bodies), "mixed");
    }

    #[test]
    fn pool_rows_convert_items_and_reject_missing_date() {
        let body = pool(
            "2026-11-27",
            "up",
            serde_json::json!([{
                "symbol": "000158.SZ", "name": "常山北明", "market": 0,
                "price": 15.27, "change_pct": 10.0144, "boards": 2,
                "limit_stat": { "days": 2, "times": 2 },
            }]),
        );
        let rows = pool_rows(&body, "up").expect("转换历史行");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].pool_date,
            NaiveDate::from_ymd_opt(2026, 11, 27).expect("日期")
        );
        assert_eq!(rows[0].kind, "up");
        assert_eq!(rows[0].boards, Some(2));
        assert_eq!(
            rows[0].limit_stat,
            Some(serde_json::json!({ "days": 2, "times": 2 }))
        );

        let missing_date = serde_json::json!({ "items": [] });
        assert_eq!(
            pool_rows(&missing_date, "up")
                .expect_err("缺 date")
                .status(),
            StatusCode::BAD_GATEWAY
        );
    }

    // ------------------------------------------------------- combo-risk（#172）

    fn combo_query(symbols: &str) -> ComboRiskQuery {
        ComboRiskQuery {
            symbols: Some(symbols.to_owned()),
            ..ComboRiskQuery::default()
        }
    }

    #[test]
    fn combo_risk_defaults_to_equal_weights_and_the_benchmark() {
        let params = parse_combo_risk(&combo_query("600519.sh, 000001.sz")).expect("合法请求");
        assert_eq!(params.symbols, vec!["600519.SH", "000001.SZ"]);
        assert_eq!(params.days, combo_risk::DEFAULT_WINDOW);
        assert_eq!(params.benchmark, combo_risk::DEFAULT_BENCHMARK);
        assert!(!params.weights_given);
        assert_eq!(params.weights, vec![0.5, 0.5]);
    }

    #[test]
    fn combo_risk_custom_weights_are_normalized() {
        let query = ComboRiskQuery {
            symbols: Some("600519.SH,000001.SZ".to_owned()),
            weights: Some("1,3".to_owned()),
            days: Some("250".to_owned()),
            benchmark: Some("000905.sh".to_owned()),
            ..ComboRiskQuery::default()
        };
        let params = parse_combo_risk(&query).expect("合法请求");
        assert!(params.weights_given);
        assert!((params.weights[0] - 0.25).abs() < 1e-12);
        assert!((params.weights[1] - 0.75).abs() < 1e-12);
        assert_eq!(params.days, 250);
        assert_eq!(params.benchmark, "000905.SH");
    }

    #[test]
    fn combo_risk_accepts_window_as_the_days_alias() {
        let query = ComboRiskQuery {
            symbols: Some("600519.SH".to_owned()),
            window: Some("120".to_owned()),
            ..ComboRiskQuery::default()
        };
        assert_eq!(parse_combo_risk(&query).expect("合法请求").days, 120);
    }

    #[test]
    fn combo_risk_rejects_bad_symbols_and_weights() {
        // 缺 symbols。
        assert!(parse_combo_risk(&ComboRiskQuery::default()).is_err());
        // 空项 / 重复 / 超过 10 只。
        assert!(parse_combo_risk(&combo_query("600519.SH,,000001.SZ")).is_err());
        assert!(parse_combo_risk(&combo_query("600519.SH,600519.sh")).is_err());
        let eleven = [
            "600519.SH",
            "000001.SZ",
            "300750.SZ",
            "601318.SH",
            "600036.SH",
            "000858.SZ",
            "600900.SH",
            "000300.SH",
            "399001.SZ",
            "399006.SZ",
            "600000.SH",
        ]
        .join(",");
        assert!(parse_combo_risk(&combo_query(&eleven)).is_err());
        // weights：数量不符 / 负数 / 全 0 / 非数字。
        let with_weights = |weights: &str| ComboRiskQuery {
            symbols: Some("600519.SH,000001.SZ".to_owned()),
            weights: Some(weights.to_owned()),
            ..ComboRiskQuery::default()
        };
        assert!(parse_combo_risk(&with_weights("1")).is_err());
        assert!(parse_combo_risk(&with_weights("1,-1")).is_err());
        assert!(parse_combo_risk(&with_weights("0,0")).is_err());
        assert!(parse_combo_risk(&with_weights("a,b")).is_err());
        // 单项有限、总和溢出为 inf：明确 400，不静默回退等权。
        assert!(parse_combo_risk(&with_weights("1e308,1e308")).is_err());
        // 会改掉转发 query 结构的字符：400。
        assert!(parse_combo_risk(&combo_query("600519.SH&benchmark=600000.SH")).is_err());
        let bad_benchmark = ComboRiskQuery {
            symbols: Some("600519.SH".to_owned()),
            benchmark: Some("000300.SH&limit=1".to_owned()),
            ..ComboRiskQuery::default()
        };
        assert!(parse_combo_risk(&bad_benchmark).is_err());
    }

    #[test]
    fn combo_risk_rejects_out_of_range_days() {
        for days in ["59", "251", "0", "abc"] {
            let query = ComboRiskQuery {
                symbols: Some("600519.SH".to_owned()),
                days: Some(days.to_owned()),
                ..ComboRiskQuery::default()
            };
            let error = parse_combo_risk(&query).expect_err("days 应被拒绝");
            assert_eq!(error.status(), StatusCode::BAD_REQUEST, "days={days}");
        }
    }
}

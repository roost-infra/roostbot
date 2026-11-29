//! 技术指标端点：`GET /api/v1/market-data/indicators/{symbol}`（ADR 0019 §6）。
//!
//! 形状**不用**行情代理层那层 `{data, as_of, stale, source}` 信封：指标响应是
//! "行情 + 算出来的线"，ADR 0019 把它钉成
//! `{symbol, period, as_of, bars, indicators}`。`as_of` 仍是数据时间（取自同一条
//! 日线取数链路的信封），前端拿它判断"这些线算到哪一天"。
//!
//! ## 取数
//!
//! 日线**复用** `market_data` 的取数链路（[`native::daily_envelope`]）：配了
//! `ROOSTBOT_MARKET_BASE_URL` 走代理层，没配走原生东财 provider。这里不新写
//! 一套东财客户端，也不自己拼上游 URL。
//!
//! ## 参数
//!
//! - `symbol`：必填，路径段（`600519.SH` / `AAPL` / `000300.SH`）。
//! - `period`：`1day`（默认）| `1week` | `1month`；周 / 月线由日线重采样
//!   （[`roostbot_market::indicators::resample`]）。未知值 → 400，不静默回落。
//! - `days`：**取多少根日线**，默认 120、上限 1000；周 / 月线是在这 `days` 根日线
//!   上重采样的，所以 `period=1week&days=120` 大约回 24 根周线。非数字 / 0 / 超上限 → 400。
//! - `periods`：逗号分隔，取值 `MA,EMA,MACD,KDJ,RSI,BOLL,ATR`（默认全部）+ 可选 `OBV`。
//!   未知名字 → 400（宁可报错，也不要静默少画一条线）。`OBV` 不在 ADR 0019 §6 的
//!   默认形状里，只在显式请求时出现，避免前端拿到的键集合漂移。
//!
//! ## 对齐
//!
//! `indicators` 里每一条线都与 `bars` **等长、下标对齐**，窗口不足处是 `null`
//! （不是 0、不截断）——这条不变量由 `roostbot_market::indicators` 的单测钉住，
//! 端点这一层只负责不破坏它。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use roostbot_market::indicators::{self, Bar, Period};

use crate::error::ApiError;
use crate::error::market::MarketError;
use crate::market::native;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(
    Method::GET,
    "/api/v1/market-data/indicators/{symbol}",
    || get(indicators_route),
)];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 默认取多少根日线（ADR 0019 §6 的 `days=120`）。
const DEFAULT_DAYS: u32 = 120;
/// 日线上限：MA60 要 60 根预热，1000 根足够画一年多的指标。
const MAX_DAYS: u32 = 1000;

/// 查询参数。全部按 `Option<String>` 收，再自己解析：这样非法值由本层的
/// `bad_request` 统一出口报错（axum 的默认拒绝格式与 `error.rs` 不一致）。
#[derive(Debug, Default, Deserialize)]
struct IndicatorsQuery {
    periods: Option<String>,
    days: Option<String>,
    period: Option<String>,
}

/// `periods=` 认识的名字。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndicatorKey {
    Ma,
    Ema,
    Macd,
    Kdj,
    Rsi,
    Boll,
    Atr,
    Obv,
}

impl IndicatorKey {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "MA" => Some(Self::Ma),
            "EMA" => Some(Self::Ema),
            "MACD" => Some(Self::Macd),
            "KDJ" => Some(Self::Kdj),
            "RSI" => Some(Self::Rsi),
            "BOLL" => Some(Self::Boll),
            "ATR" => Some(Self::Atr),
            "OBV" => Some(Self::Obv),
            _ => None,
        }
    }
}

/// `periods` 未传时的默认集合：ADR 0019 §6 的 7 个（不含 `OBV`）。
const DEFAULT_INDICATORS: [IndicatorKey; 7] = [
    IndicatorKey::Ma,
    IndicatorKey::Ema,
    IndicatorKey::Macd,
    IndicatorKey::Kdj,
    IndicatorKey::Rsi,
    IndicatorKey::Boll,
    IndicatorKey::Atr,
];

async fn indicators_route(
    State(state): State<AppState>,
    AxumPath(symbol): AxumPath<String>,
    Query(query): Query<IndicatorsQuery>,
) -> Result<Response, MarketError> {
    let symbol = symbol.trim().to_owned();
    if symbol.is_empty() {
        return Err(invalid("symbol 不能为空"));
    }
    let period = parse_period(query.period.as_deref())?;
    let days = parse_days(query.days.as_deref())?;
    let requested = parse_periods(query.periods.as_deref())?;

    let envelope = native::daily_envelope(&state, &symbol, days).await?;
    let as_of = envelope.get("as_of").cloned().unwrap_or(Value::Null);
    let rows = envelope
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let daily: Vec<Bar> = rows.iter().filter_map(bar_from_row).collect();
    // 周 / 月线：在日线上重采样，指标算在重采样后的 bars 上（口径见 indicators 模块）。
    let bars = indicators::resample(&daily, period);

    let close: Vec<f64> = bars.iter().map(|bar| bar.close).collect();
    let mut lines = Map::new();
    for key in &requested {
        match key {
            IndicatorKey::Ma => {
                let ma: Map<String, Value> = indicators::MA_WINDOWS
                    .iter()
                    .map(|window| {
                        (
                            format!("ma{window}"),
                            to_value(indicators::sma(&close, *window)),
                        )
                    })
                    .collect();
                lines.insert("MA".to_owned(), Value::Object(ma));
            }
            IndicatorKey::Ema => {
                let ema: Map<String, Value> = indicators::EMA_WINDOWS
                    .iter()
                    .map(|window| {
                        (
                            format!("ema{window}"),
                            to_value(indicators::ema(&close, *window)),
                        )
                    })
                    .collect();
                lines.insert("EMA".to_owned(), Value::Object(ema));
            }
            IndicatorKey::Macd => {
                let macd = indicators::macd(&close);
                lines.insert(
                    "MACD".to_owned(),
                    json!({
                        "dif": to_value(macd.dif),
                        "dea": to_value(macd.dea),
                        "hist": to_value(macd.hist),
                    }),
                );
            }
            IndicatorKey::Kdj => {
                let kdj = indicators::kdj(&bars);
                lines.insert(
                    "KDJ".to_owned(),
                    json!({
                        "k": to_value(kdj.k),
                        "d": to_value(kdj.d),
                        "j": to_value(kdj.j),
                    }),
                );
            }
            IndicatorKey::Rsi => {
                let rsi: Map<String, Value> = indicators::RSI_WINDOWS
                    .iter()
                    .map(|window| {
                        (
                            format!("rsi{window}"),
                            to_value(indicators::rsi(&close, *window)),
                        )
                    })
                    .collect();
                lines.insert("RSI".to_owned(), Value::Object(rsi));
            }
            IndicatorKey::Boll => {
                let boll = indicators::boll(&close);
                lines.insert(
                    "BOLL".to_owned(),
                    json!({
                        "upper": to_value(boll.upper),
                        "mid": to_value(boll.mid),
                        "lower": to_value(boll.lower),
                    }),
                );
            }
            IndicatorKey::Atr => {
                lines.insert(
                    "ATR".to_owned(),
                    json!({
                        "atr14": to_value(indicators::atr(&bars, indicators::ATR_WINDOW)),
                    }),
                );
            }
            IndicatorKey::Obv => {
                lines.insert(
                    "OBV".to_owned(),
                    json!({ "obv": to_value(indicators::obv(&bars)) }),
                );
            }
        }
    }

    let body = json!({
        // 回显 provider 规范化后的 symbol（`aapl` → `AAPL`），拿不到就回显请求值。
        "symbol": envelope
            .get("symbol")
            .and_then(Value::as_str)
            .map_or(symbol, str::to_owned),
        "period": period.as_str(),
        "as_of": as_of,
        "bars": bars.iter().map(bar_to_json).collect::<Vec<Value>>(),
        "indicators": Value::Object(lines),
    });
    let mut response = (StatusCode::OK, Json(body)).into_response();
    if envelope
        .get("stale")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        // 与 `/market-data/*` 同一约定：降级数据带 `Warning: 110`。
        // ADR 0019 的指标响应没有 `stale` 字段（形状钉死），退化的情况由 `as_of`
        // 加这个响应头表达——前端据此显示"数据时间"，不会把旧线当实时线。
        response.headers_mut().insert(
            header::WARNING,
            HeaderValue::from_static("110 - \"Response is stale\""),
        );
    }
    Ok(response)
}

/// `period=`：默认日线；未知值 400。
fn parse_period(raw: Option<&str>) -> Result<Period, MarketError> {
    match raw {
        None | Some("") => Ok(Period::Day),
        Some(raw) => Period::parse(raw)
            .ok_or_else(|| invalid(format!("period 只接受 1day / 1week / 1month，收到 `{raw}`"))),
    }
}

/// `days=`：默认 120；非数字 / 0 / 超 1000 → 400（不静默夹到边界）。
fn parse_days(raw: Option<&str>) -> Result<u32, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(DEFAULT_DAYS);
    };
    let days = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| invalid(format!("days 必须是 1..={MAX_DAYS} 的整数，收到 `{raw}`")))?;
    if days == 0 || days > MAX_DAYS {
        return Err(invalid(format!(
            "days 必须是 1..={MAX_DAYS} 的整数，收到 `{days}`"
        )));
    }
    Ok(days)
}

/// `periods=`：默认 7 条；未知名字 400；重复名字去重并按固定顺序输出。
fn parse_periods(raw: Option<&str>) -> Result<Vec<IndicatorKey>, MarketError> {
    let Some(raw) = raw.filter(|raw| !raw.trim().is_empty()) else {
        return Ok(DEFAULT_INDICATORS.to_vec());
    };
    let mut requested: Vec<IndicatorKey> = Vec::new();
    for name in raw.split(',') {
        if name.trim().is_empty() {
            continue;
        }
        let key = IndicatorKey::parse(name).ok_or_else(|| {
            invalid(format!(
                "periods 只接受 MA / EMA / MACD / KDJ / RSI / BOLL / ATR / OBV，收到 `{name}`"
            ))
        })?;
        if !requested.contains(&key) {
            requested.push(key);
        }
    }
    if requested.is_empty() {
        return Err(invalid("periods 至少给一个指标名"));
    }
    // 输出顺序固定（不跟请求顺序走），前端拿到的键集合与顺序都可预期。
    const ORDER: [IndicatorKey; 8] = [
        IndicatorKey::Ma,
        IndicatorKey::Ema,
        IndicatorKey::Macd,
        IndicatorKey::Kdj,
        IndicatorKey::Rsi,
        IndicatorKey::Boll,
        IndicatorKey::Atr,
        IndicatorKey::Obv,
    ];
    Ok(ORDER
        .into_iter()
        .filter(|key| requested.contains(key))
        .collect())
}

/// 400 + `code: bad_request`（错误只从 `error.rs` 的出口出，handler 不拼状态码）。
fn invalid(message: impl Into<String>) -> MarketError {
    MarketError::Api(ApiError::bad_request_with(json!({
        "code": "bad_request",
        "message": message.into(),
    })))
}

/// 一根 K 线 → `{t, o, h, l, c, v}`（ADR 0019 §6 的短键：K 线数组按日线页面几百根传，
/// 全名键会把响应放大一倍）。
fn bar_to_json(bar: &Bar) -> Value {
    json!({
        "t": bar.date.format("%Y-%m-%d").to_string(),
        "o": bar.open,
        "h": bar.high,
        "l": bar.low,
        "c": bar.close,
        "v": bar.volume,
    })
}

/// 日线行（`{time, open, high, low, close, volume, time_iso}`）→ [`Bar`]。
///
/// 交易日取 `time_iso` 的**交易所本地日期**；没有 `time_iso` 时退回 `time`
/// （Unix 毫秒）的 UTC 日期——只有老上游 / 测试夹具才会缺 `time_iso`。
fn bar_from_row(row: &Value) -> Option<Bar> {
    let date = row
        .get("time_iso")
        .and_then(Value::as_str)
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|time| time.date_naive())
        .or_else(|| {
            row.get("time")
                .and_then(Value::as_i64)
                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
                .map(|time| time.date_naive())
        })?;
    Some(Bar {
        date,
        open: number(row, "open")?,
        high: number(row, "high")?,
        low: number(row, "low")?,
        close: number(row, "close")?,
        volume: number(row, "volume").unwrap_or(0.0),
    })
}

fn number(row: &Value, key: &str) -> Option<f64> {
    row.get(key).and_then(Value::as_f64)
}

/// `Vec<Option<f64>>` → JSON 数组（预热期是 `null`）。序列化失败退化成 `null`：
/// 只可能是 NaN / 无穷（上游脏数据），那种位置本来就该是"没有值"。
fn to_value(series: Vec<Option<f64>>) -> Value {
    serde_json::to_value(series).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(periods: Option<&str>, days: Option<&str>, period: Option<&str>) -> IndicatorsQuery {
        IndicatorsQuery {
            periods: periods.map(str::to_owned),
            days: days.map(str::to_owned),
            period: period.map(str::to_owned),
        }
    }

    #[test]
    fn defaults_are_the_adr_ones() {
        let parsed = query(None, None, None);
        assert_eq!(
            parse_period(parsed.period.as_deref()).expect("默认日线"),
            Period::Day
        );
        assert_eq!(parse_days(parsed.days.as_deref()).expect("默认 120"), 120);
        assert_eq!(
            parse_periods(parsed.periods.as_deref()).expect("默认 7 条"),
            DEFAULT_INDICATORS.to_vec()
        );
    }

    #[test]
    fn unknown_values_are_rejected_instead_of_falling_back() {
        assert!(parse_period(Some("1min")).is_err());
        assert!(parse_days(Some("abc")).is_err());
        assert!(parse_days(Some("0")).is_err());
        assert!(parse_days(Some("1001")).is_err());
        assert!(parse_periods(Some("MA,FOO")).is_err());
        assert!(parse_periods(Some(",")).is_err());
    }

    #[test]
    fn periods_are_deduped_and_ordered() {
        assert_eq!(
            parse_periods(Some("rsi,MA,MA")).expect("合法"),
            vec![IndicatorKey::Ma, IndicatorKey::Rsi]
        );
        // OBV 只在显式请求时出现（默认集合里没有）。
        assert_eq!(
            parse_periods(Some("OBV")).expect("合法"),
            vec![IndicatorKey::Obv]
        );
    }

    #[test]
    fn invalid_query_maps_to_400_bad_request() {
        let error = invalid("坏了".to_owned());
        assert_eq!(error.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "bad_request");
        // 生产路径传的是 `&'static str`（`invalid("symbol 不能为空")`）：
        // 这个签名必须同时接受借用与拥有，否则 handler 编译不过（回归 #121）。
        let borrowed = invalid("symbol 不能为空");
        assert_eq!(borrowed.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(borrowed.detail_json()["message"], "symbol 不能为空");
    }
}

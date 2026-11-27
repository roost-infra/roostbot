//! 原生数据源（东方财富）到既有 `market-data` 契约的适配层。
//!
//! 路由表、路径与 query 都不变：`ROOSTBOT_MARKET_BASE_URL` 配了走
//! [`proxy::forward`](crate::market::proxy::forward)，没配且原生未禁用就走这里。
//! 两条路径的响应形状完全一致（`{data, as_of, stale, source}`），前端与行情
//! 工具不需要知道数据来自哪里。
//!
//! 这里**只做翻译**：路径 → provider 方法、provider 的
//! [`roostbot_market::MarketError`] → [`MarketError`]、信封 → HTTP 响应
//! （stale 带 `Warning: 110`，与代理层同一约定）。

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use roostbot_market::{BarsQuery, InstrumentKind, MarketProvider, SnapshotKind};

use crate::error::ApiError;
use crate::error::market::MarketError;
use crate::market::proxy;
use crate::state::AppState;

/// 原生路径的前缀。
const PREFIX: &str = "/api/v1/market-data/";

/// 一次原生转发。`path` 与 query 的写法必须与 `routes/market_data.rs` 一致。
pub async fn forward(
    state: &AppState,
    path: &str,
    query: Option<&str>,
) -> Result<Response, MarketError> {
    let Some(provider) = state.market_provider.as_ref() else {
        return Err(MarketError::Unconfigured);
    };
    let params = parse_params(query);
    let route = path.strip_prefix(PREFIX).unwrap_or(path);

    let envelope = if let Some(symbol) = route.strip_prefix("snapshots/stocks/") {
        single_snapshot(state, SnapshotKind::Stocks, &decode(symbol)).await?
    } else if let Some(kind) = route
        .strip_prefix("snapshots/")
        .and_then(SnapshotKind::from_segment)
    {
        let symbols = symbols_param(&params);
        provider
            .snapshots(kind, &symbols)
            .await
            .map_err(map_error)?
    } else if let Some(rest) = route.strip_prefix("intraday/") {
        let (kind, symbol) = split_kind_symbol(rest)?;
        let interval = param(&params, "interval").unwrap_or("1min");
        provider
            .intraday(kind, &symbol, interval)
            .await
            .map_err(map_error)?
    } else if let Some(rest) = route.strip_prefix("daily/") {
        let (kind, symbol) = split_kind_symbol(rest)?;
        provider
            .daily_range(kind, &symbol, param(&params, "from"), param(&params, "to"))
            .await
            .map_err(map_error)?
    } else if let Some(instrument) = route.strip_prefix("bars/") {
        let bars_query = BarsQuery {
            schema: param(&params, "schema").unwrap_or("ohlcv-1m").to_owned(),
            after: param(&params, "after").and_then(|raw| raw.parse::<i64>().ok()),
            limit: param(&params, "limit").and_then(|raw| raw.parse::<u32>().ok()),
        };
        provider
            .bars(&decode(instrument), &bars_query)
            .await
            .map_err(map_error)?
    } else if route == "search/stocks" {
        let query = param(&params, "query").unwrap_or_default();
        let limit = param(&params, "limit")
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(10);
        provider.search(query, limit).await.map_err(map_error)?
    } else if route == "market-status" {
        provider.market_status().await.map_err(map_error)?
    } else {
        // overview / analyst-data 只来自上游：原生数据源不伪造这两块。
        return Err(MarketError::Unconfigured);
    };
    Ok(respond(envelope))
}

/// 单标的快照：`/snapshots/stocks/{symbol}` 在契约里直接回一行，不包 `snapshots`。
async fn single_snapshot(
    state: &AppState,
    kind: SnapshotKind,
    symbol: &str,
) -> Result<Value, MarketError> {
    let Some(provider) = state.market_provider.as_ref() else {
        return Err(MarketError::Unconfigured);
    };
    let envelope = provider
        .snapshots(kind, &[symbol.to_owned()])
        .await
        .map_err(map_error)?;
    let Some(row) = envelope.pointer("/data/snapshots/0").cloned() else {
        return Err(MarketError::Api(ApiError::NotFound(format!(
            "未知标的：{symbol}"
        ))));
    };
    Ok(json!({
        "data": row,
        "as_of": envelope.get("as_of").cloned().unwrap_or(Value::Null),
        "stale": envelope.get("stale").cloned().unwrap_or(json!(false)),
        "source": envelope.get("source").cloned().unwrap_or(json!("upstream")),
    }))
}

/// `/api/v1/market-data/status` 的原生版本：回显 provider 观察到的健康度。
pub async fn status(state: &AppState) -> Response {
    let Some(provider) = state.market_provider.as_ref() else {
        return proxy::status(state).await;
    };
    let health = provider.health();
    let now = Utc::now();
    let body = json!({
        "configured": true,
        "upstream": health.upstream(),
        "consecutive_failures": health.consecutive_failures,
        "last_status": health.last_status,
        "last_error": health.last_error,
        "retry_after_secs": Value::Null,
        "cooldown_until": Value::Null,
        "last_success_at": health.last_success_at.map(format_as_of),
        "last_failure_at": health.last_failure_at.map(format_as_of),
        "source": "eastmoney",
        "as_of": format_as_of(now),
    });
    (StatusCode::OK, Json(body)).into_response()
}

/// `POST /stocks/names` 的请求体。
#[derive(Debug, Default, Deserialize)]
pub struct NamesBody {
    #[serde(default)]
    pub symbols: Vec<String>,
}

/// `POST /stocks/names` 的原生版本：`data = {names: {SYM: 名称}, count}`。
pub async fn names(state: &AppState, body: &Bytes) -> Result<Response, MarketError> {
    let Some(provider) = state.market_provider.as_ref() else {
        return Err(MarketError::Unconfigured);
    };
    let request: NamesBody = serde_json::from_slice(body).unwrap_or_default();
    let envelope = provider.names(&request.symbols).await.map_err(map_error)?;
    Ok(respond(envelope))
}

/// 信封 → HTTP 响应；`stale: true` 时补 `Warning: 110`（与代理层一致）。
pub fn respond(envelope: Value) -> Response {
    let stale = envelope
        .get("stale")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut response = (StatusCode::OK, Json(envelope)).into_response();
    if stale {
        response.headers_mut().insert(
            header::WARNING,
            HeaderValue::from_static("110 - \"Response is stale\""),
        );
    }
    response
}

/// 原生错误 → 代理层错误（HTTP 面复用同一条出口）。
pub fn map_error(err: roostbot_market::MarketError) -> MarketError {
    match err {
        roostbot_market::MarketError::NotFound { symbol } => {
            MarketError::Api(ApiError::NotFound(format!("未知标的：{symbol}")))
        }
        roostbot_market::MarketError::Upstream { status, message } => {
            MarketError::UpstreamUnavailable {
                message: status.map_or(message.clone(), |status| {
                    format!("{message}（HTTP {status}）")
                }),
            }
        }
        roostbot_market::MarketError::RateLimited { retry_after_secs } => {
            MarketError::RateLimited { retry_after_secs }
        }
        roostbot_market::MarketError::Invalid { message } => {
            MarketError::UpstreamInvalid { message }
        }
        roostbot_market::MarketError::Rejected { status } => MarketError::UpstreamRejected {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        },
    }
}

fn format_as_of(time: chrono::DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 解析 `stocks/AAPL` 这样的路径尾段。
fn split_kind_symbol(rest: &str) -> Result<(InstrumentKind, String), MarketError> {
    let (kind, symbol) = rest.split_once('/').ok_or(MarketError::Unconfigured)?;
    let kind = InstrumentKind::from_segment(kind).ok_or(MarketError::Unconfigured)?;
    Ok((kind, decode(symbol)))
}

fn symbols_param(params: &[(String, String)]) -> Vec<String> {
    param(params, "symbols")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_owned)
        .collect()
}

fn param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn parse_params(query: Option<&str>) -> Vec<(String, String)> {
    query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect()
}

/// RFC 3986 百分号解码（`encode_segment` 的逆运算）。
fn decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = &raw[index + 1..index + 3];
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_are_decoded() {
        let params = parse_params(Some("symbols=AAPL%2CMSFT&query=%E8%8C%85%E5%8F%B0&limit=5"));
        assert_eq!(param(&params, "symbols"), Some("AAPL,MSFT"));
        assert_eq!(param(&params, "query"), Some("茅台"));
        assert_eq!(param(&params, "limit"), Some("5"));
        assert_eq!(symbols_param(&params), vec!["AAPL", "MSFT"]);
    }

    #[test]
    fn path_segments_are_decoded() {
        assert_eq!(decode("BRK%20B"), "BRK B");
        assert_eq!(decode("a%2Fb"), "a/b");
        assert_eq!(decode("600519.SH"), "600519.SH");
    }

    #[test]
    fn provider_errors_keep_their_retry_semantics() {
        let error = map_error(roostbot_market::MarketError::RateLimited {
            retry_after_secs: 7,
        });
        assert!(matches!(
            error,
            MarketError::RateLimited {
                retry_after_secs: 7
            }
        ));
        let error = map_error(roostbot_market::MarketError::NotFound {
            symbol: "NOPE".to_owned(),
        });
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }
}

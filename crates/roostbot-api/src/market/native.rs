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
//!
//! 面板接口（`/stocks/{symbol}/overview`、`/stocks/{symbol}/analyst-data`）也
//! 走原生：报价来自 push2，资料 / 财务 / 评级来自东财美股 F10（只覆盖美股）。
//! 数据源没有的接口（例如财报日历）由 provider 返回
//! [`roostbot_market::MarketError::Unavailable`]，这里翻成 **501 + 稳定 code**，
//! 不返回空数组（空数组会被前端读成"没有分析师覆盖 / 没有财报"）。

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use roostbot_market::{BarsQuery, InstrumentKind, SnapshotKind};

use crate::error::ApiError;
use crate::error::market::MarketError;
use crate::market::{Forward, Shape, proxy, ttl};
use crate::state::AppState;

/// 原生路径的前缀。
const PREFIX: &str = "/api/v1/market-data/";

/// 代理模式下读上游信封体的上限（日线 1000 根约 150KB，留足余量）。
const MAX_ENVELOPE_BYTES: usize = 4 * 1024 * 1024;

/// 日线信封，**与 `/market-data/daily/stocks/{symbol}` 同一条取数链路**。
///
/// 给"后端还要再算一层"的路由复用（指标 / 组合风险）：配了
/// `ROOSTBOT_MARKET_BASE_URL` 就走代理层，没配就走原生 provider——不会出现
/// "指标端点自己拼一个上游 URL"的第二套客户端。
///
/// 返回的就是那个端点的响应体：`data` 是日线行数组
/// （`{time, open, high, low, close, volume, time_iso}`），另有 `as_of` / `stale` / `source`。
pub async fn daily_envelope(
    state: &AppState,
    symbol: &str,
    days: u32,
) -> Result<Value, MarketError> {
    if state.settings.market_base_url.is_some() {
        let path = format!(
            "/api/v1/market-data/daily/stocks/{}",
            crate::market::encode_segment(symbol)
        );
        let query = format!("days={days}");
        let response = proxy::forward(
            state,
            Forward {
                method: Method::GET,
                path: &path,
                query: Some(&query),
                body: None,
                ttl: Some(ttl::DAILY),
                authorization: None,
                shape: Shape::Envelope,
            },
        )
        .await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_ENVELOPE_BYTES)
            .await
            .map_err(|err| MarketError::UpstreamInvalid {
                message: format!("读日线响应失败：{err}"),
            })?;
        let envelope: Value =
            serde_json::from_slice(&bytes).map_err(|err| MarketError::UpstreamInvalid {
                message: format!("日线响应不是 JSON：{err}"),
            })?;
        if !status.is_success() {
            // 代理层已经把上游错误写成 `{detail: {code, message}}`；这里原样转成
            // 502，不把"上游拒绝"伪装成"标的不存在"。
            return Err(MarketError::UpstreamUnavailable {
                message: format!("日线上游返回 {status}"),
            });
        }
        return Ok(envelope);
    }
    let Some(provider) = state.market_provider.as_ref() else {
        return Err(MarketError::Unconfigured);
    };
    provider
        .daily(InstrumentKind::Stock, symbol, days)
        .await
        .map_err(map_error)
}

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
    } else if let Some(rest) = route.strip_prefix("details/") {
        let (kind, symbol) = split_kind_symbol(rest)?;
        let limit = param(&params, "limit")
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .unwrap_or(roostbot_market::eastmoney::DEFAULT_DETAILS_LIMIT);
        provider
            .details(kind, &symbol, limit)
            .await
            .map_err(map_error)?
    } else if let Some(rest) = route.strip_prefix("daily/") {
        let (kind, symbol) = split_kind_symbol(rest)?;
        let from = param(&params, "from");
        let to = param(&params, "to");
        if from.is_some() || to.is_some() {
            provider
                .daily_range(kind, &symbol, from, to)
                .await
                .map_err(map_error)?
        } else {
            // `/daily/*?days=N`：之前这里忽略 days、固定 250 根。现在按契约
            // 把 days 交给 provider 的 `daily(kind, symbol, days)`。
            let days = param(&params, "days")
                .and_then(|raw| raw.trim().parse::<u32>().ok())
                .unwrap_or(roostbot_market::eastmoney::DEFAULT_DAILY_DAYS);
            provider
                .daily(kind, &symbol, days)
                .await
                .map_err(map_error)?
        }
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
    } else if let Some(symbol) = route
        .strip_prefix("stocks/")
        .and_then(|rest| rest.strip_suffix("/overview"))
    {
        provider
            .overview(InstrumentKind::Stock, &decode(symbol))
            .await
            .map_err(map_error)?
    } else if let Some(symbol) = route
        .strip_prefix("stocks/")
        .and_then(|rest| rest.strip_suffix("/analyst-data"))
    {
        provider
            .analyst_data(InstrumentKind::Stock, &decode(symbol))
            .await
            .map_err(map_error)?
    } else {
        // 其余路径（新闻 / 市场 / 研究）只来自上游：原生不伪造。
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
    let Some(row) = envelope.pointer("/snapshots/0").cloned() else {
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
    // 每源的熔断 / 指标：面板侧据此看到"正在用哪个源、哪个源被熔断了"。
    let sources: Vec<Value> = health
        .sources
        .iter()
        .map(|source| {
            json!({
                "source": source.source,
                "state": source.state,
                "requests": source.requests,
                "failures": source.failures,
                "opens": source.opens,
                "skips": source.skips,
                "consecutive_failures": source.consecutive_failures,
                "cooldown_secs": source.cooldown_secs,
                "last_status": source.last_status,
                "last_error": source.last_error,
                "last_success_at": source.last_success_at.map(format_as_of),
            })
        })
        .collect();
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
        // 单源部署（测试 / 注入 EastmoneyProvider）时为空数组。
        "sources": sources,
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
        // 数据源没有这个接口：501 + 稳定 code，不降级成空数组。
        roostbot_market::MarketError::Unavailable { code, message } => {
            MarketError::SourceUnavailable { code, message }
        }
        // 请求合法但数据不够算：422 + 稳定 code，前端据此提示"历史不足"，
        // 而不是当网络错误重试。
        roostbot_market::MarketError::InsufficientHistory { available, minimum } => {
            MarketError::Api(ApiError::unprocessable_with(json!({
                "code": "insufficient_history",
                "message": format!(
                    "组合风险需要至少 {minimum} 个对齐交易日的历史，当前只有 {available} 个"
                ),
                "minimum_days": minimum,
                "available_days": available,
            })))
        }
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
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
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

    // ------------------------------------------------------------ 面板路径

    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use roostbot_core::{Env, Settings};
    use roostbot_market::{
        ChainConfig, EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport,
        MarketError as ProviderError, SourceChain,
    };
    use uuid::Uuid;

    const QUOTE_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_quote_googl.json");
    const PROFILE_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_profile_googl.json");
    const SECURITY_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_security_googl.json");
    const INDICATORS_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_indicators_googl.json");
    const CASHFLOW_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_cashflow_googl.json");
    const KLINE_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/overview_kline_googl.json");
    const RATINGS_GOOGL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/analyst_googl.json");

    /// 面板测试的假传输：按 URL 片段回放录制的东财响应。
    #[derive(Debug)]
    struct FakeTransport {
        routes: Vec<(&'static str, &'static str)>,
    }

    #[async_trait]
    impl HttpTransport for FakeTransport {
        async fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
            for (needle, body) in &self.routes {
                if url.contains(needle) {
                    return Ok(HttpResponse {
                        status: 200,
                        body: body.as_bytes().to_vec(),
                        retry_after_secs: None,
                    });
                }
            }
            Ok(HttpResponse {
                status: 404,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            })
        }
    }

    fn test_settings(market_disabled: bool) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-native-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn panel_state(routes: Vec<(&'static str, &'static str)>) -> AppState {
        let provider = EastmoneyProvider::with_transport(
            Arc::new(FakeTransport { routes }),
            EastmoneyConfig::default(),
        );
        AppState::builder(test_settings(false), None)
            .with_market_provider(Arc::new(provider))
            .build()
    }

    fn googl_routes() -> Vec<(&'static str, &'static str)> {
        vec![
            ("qt/stock/get?secid=105.GOOGL", QUOTE_GOOGL),
            ("reportName=RPT_USF10_INFO_ORGPROFILE", PROFILE_GOOGL),
            ("reportName=RPT_USF10_INFO_SECURITYINFO", SECURITY_GOOGL),
            ("reportName=RPT_USF10_FN_GMAININDICATOR", INDICATORS_GOOGL),
            ("reportName=RPT_USSK_FN_CASHFLOW", CASHFLOW_GOOGL),
            ("kline/get?secid=105.GOOGL", KLINE_GOOGL),
        ]
    }

    async fn json_body(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .expect("读响应体");
        serde_json::from_slice(&bytes).expect("响应体是 JSON")
    }

    /// `GET /api/v1/market-data/stocks/GOOGL/overview` 现在由原生 provider 提供。
    #[tokio::test]
    async fn overview_route_is_served_natively() {
        let state = panel_state(googl_routes());
        let response = forward(&state, "/api/v1/market-data/stocks/GOOGL/overview", None)
            .await
            .expect("原生概览");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["symbol"], "GOOGL");
        assert_eq!(body["source"], "eastmoney");
        assert_eq!(body["stale"], false);
        assert_eq!(body["quote"]["price"], 274.96);
        assert_eq!(body["profile"]["exchange"], "NASDAQ");
        assert!(
            body["quarterlyFundamentals"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "季度财务必须有内容：{body}"
        );
        let as_of = body["as_of"].as_str().expect("as_of");
        assert!(
            as_of.contains("-05:00") || as_of.contains("-04:00"),
            "信封时间要带交易所时区：{as_of}"
        );
    }

    /// `GET .../stocks/GOOGL/analyst-data` 原生成功。
    #[tokio::test]
    async fn analyst_route_is_served_natively() {
        let state = panel_state(vec![
            ("qt/stock/get?secid=105.GOOGL", QUOTE_GOOGL),
            ("reportName=RPT_USF10_INFO_ORGRATING", RATINGS_GOOGL),
        ]);
        let response = forward(
            &state,
            "/api/v1/market-data/stocks/GOOGL/analyst-data",
            None,
        )
        .await
        .expect("原生分析师数据");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["symbol"], "GOOGL");
        assert_eq!(body["source"], "eastmoney");
        assert!(
            body["grades"]
                .as_array()
                .is_some_and(|grades| grades.len() == 2),
            "评级变化：{body}"
        );
    }

    /// 非美股：provider 报不可用 → API 层 501 + 稳定 code（不是 200 空数组）。
    #[tokio::test]
    async fn analyst_route_is_501_for_a_listing_without_a_source() {
        let state = panel_state(vec![]);
        let error = forward(
            &state,
            "/api/v1/market-data/stocks/600519.SH/analyst-data",
            None,
        )
        .await
        .expect_err("非美股没有评级数据源");
        match &error {
            MarketError::SourceUnavailable { code, .. } => {
                assert_eq!(*code, "analyst_data_unavailable");
            }
            other => panic!("应为 SourceUnavailable，实际 {other:?}"),
        }
        assert_eq!(error.status(), StatusCode::NOT_IMPLEMENTED);
        let detail = error.detail_json();
        assert_eq!(detail["code"], "analyst_data_unavailable");
        assert!(detail["message"].is_string());
    }

    /// 501 的 HTTP 形状：`{detail: {code, message}}`，状态码 501。
    #[tokio::test]
    async fn unavailable_response_is_501_with_a_stable_detail_code() {
        let response = MarketError::SourceUnavailable {
            code: "earnings_calendar_unavailable",
            message: "没有数据源".to_owned(),
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = json_body(response).await;
        assert_eq!(body["detail"]["code"], "earnings_calendar_unavailable");
        assert_eq!(body["detail"]["message"], "没有数据源");
    }

    /// 未配上游、原生禁用 → 仍然 503 `market_unconfigured`（旧语义不变）。
    #[tokio::test]
    async fn disabled_native_keeps_the_unconfigured_shape() {
        let state = AppState::builder(test_settings(true), None).build();
        assert!(state.market_provider.is_none(), "禁用原生时没有 provider");
        assert!(!crate::market::native_available(&state));
        let error = forward(&state, "/api/v1/market-data/stocks/GOOGL/overview", None)
            .await
            .expect_err("没有数据源");
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.detail_json()["code"], "market_unconfigured");
    }

    // ------------------------------------------------------------ 日线 days

    /// 记录请求 URL、固定回一份 K 线 fixture 的假传输。
    #[derive(Debug)]
    struct RecordingTransport {
        body: &'static str,
        urls: Mutex<Vec<String>>,
    }

    impl RecordingTransport {
        fn new(body: &'static str) -> Self {
            Self {
                body,
                urls: Mutex::new(Vec::new()),
            }
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().expect("urls 锁").clone()
        }
    }

    #[async_trait]
    impl HttpTransport for RecordingTransport {
        async fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
            self.urls.lock().expect("urls 锁").push(url.to_owned());
            Ok(HttpResponse {
                status: 200,
                body: self.body.as_bytes().to_vec(),
                retry_after_secs: None,
            })
        }
    }

    const KLINE_AAPL: &str =
        include_str!("../../../roostbot-market/tests/fixtures/kline_aapl_daily.json");
    const DEPTH_600519: &str =
        include_str!("../../../roostbot-market/tests/fixtures/snapshot_600519_depth.json");
    const DETAILS_600519: &str =
        include_str!("../../../roostbot-market/tests/fixtures/details_600519.json");

    /// `/daily/stocks/{symbol}?days=N` 必须把 `days` 传给 provider（此前被忽略、
    /// 永远 `lmt=250`）。不带 `days` 时保持默认 250 根。
    #[tokio::test]
    async fn daily_days_parameter_is_forwarded_to_the_provider() {
        let transport = Arc::new(RecordingTransport::new(KLINE_AAPL));
        let provider =
            EastmoneyProvider::with_transport(transport.clone(), EastmoneyConfig::default());
        let state = AppState::builder(test_settings(false), None)
            .with_market_provider(Arc::new(provider))
            .build();

        for (query, expected) in [
            (Some("days=5"), "lmt=5"),
            (Some("days=120"), "lmt=120"),
            (None, "lmt=250"),
        ] {
            let response = forward(&state, "/api/v1/market-data/daily/stocks/AAPL", query)
                .await
                .expect("日线成功");
            assert_eq!(response.status(), StatusCode::OK, "query={query:?}");
            let urls = transport.urls();
            let url = urls
                .last()
                .unwrap_or_else(|| panic!("没有发出请求：{query:?}"));
            assert!(url.contains(expected), "query={query:?} url={url}");
        }
    }

    // ------------------------------------------------------------ 逐笔

    /// `GET /api/v1/market-data/details/stocks/{symbol}?limit=` 由原生 provider 提供：
    /// 形状是扁平信封（`symbol` / `as_of` / `count` / `details` 在顶层）。
    #[tokio::test]
    async fn details_route_is_served_natively() {
        let state = panel_state(vec![
            ("qt/stock/get?secid=1.600519", DEPTH_600519),
            ("qt/stock/details/get", DETAILS_600519),
        ]);
        let response = forward(
            &state,
            "/api/v1/market-data/details/stocks/600519.SH",
            Some("limit=5"),
        )
        .await
        .expect("原生逐笔");
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["symbol"], "600519.SH");
        assert_eq!(body["count"], 10);
        assert_eq!(body["volume_unit"], "lot");
        assert_eq!(body["source"], "eastmoney");
        assert_eq!(body["stale"], false);
        let details = body["details"].as_array().expect("details 是数组");
        assert_eq!(details.len(), 10);
        assert_eq!(details[0]["side"], "sell");
        assert!(body["as_of"].is_string(), "{}", body["as_of"]);
    }

    /// 逐笔也要按 `stocks` / `indexes` 分段；段名不合法时走未配置分支（503），
    /// 与快照 / 日线的路径语义一致。
    #[tokio::test]
    async fn details_route_rejects_unknown_kind_segments() {
        let state = panel_state(vec![]);
        let error = forward(&state, "/api/v1/market-data/details/funds/600519.SH", None)
            .await
            .expect_err("funds 不是合法段");
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// `/market-data/status` 带上每源的熔断 / 指标快照。
    #[tokio::test]
    async fn status_reports_each_source_in_the_chain() {
        let transport = Arc::new(RecordingTransport::new("{}"));
        let chain = SourceChain::with_transport(transport, ChainConfig::default());
        let state = AppState::builder(test_settings(false), None)
            .with_market_provider(Arc::new(chain))
            .build();
        let body = json_body(status(&state).await).await;
        assert_eq!(body["source"], "eastmoney");
        assert_eq!(body["upstream"], "ok");
        let sources = body["sources"].as_array().expect("sources 是数组");
        assert_eq!(sources.len(), 3, "默认链是 eastmoney → tencent → sina");
        assert_eq!(sources[0]["source"], "eastmoney");
        assert_eq!(sources[0]["state"], "closed");
        assert_eq!(sources[0]["requests"], 0);
        assert_eq!(sources[1]["source"], "tencent");
        assert_eq!(sources[2]["source"], "sina");
    }
}

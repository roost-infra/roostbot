//! ADR 0019 §6 / #104 的指标端点契约测试：
//! `GET /api/v1/market-data/indicators/{symbol}`。
//!
//! 覆盖验收点：
//! - 200 的形状：`{symbol, period, as_of, bars, indicators}`，**没有**代理层那层
//!   `data` 信封（ADR 0019 把指标响应单独钉死）；
//! - `indicators` 里每一条线都与 `bars` **等长、下标对齐**，预热期是 `null` 而不是 0；
//! - `periods` 只回请求的那几条（`OBV` 只在显式请求时出现）；
//! - `period=1week` 走日线重采样，`days` 原样透传给上游；
//! - 未知 `period` / `periods` / `days` → 400 `bad_request`，不静默回落；
//! - 没配上游且原生禁用 → 503 `market_unconfigured`（不是空数组）；
//! - 两条取数链路都测：**原生 provider**（生产默认）与**代理模式**（配了上游）。
//!
//! 关键响应头：`content-type` 必须是 JSON；`stale` 数据要带 `Warning: 110`。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::{DateTime, TimeDelta};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings};
use roostbot_market::{
    EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport, MarketError as ProviderError,
};
use serde_json::{Value, json};
use tower::ServiceExt;

// ------------------------------------------------------------ 夹具

/// 真实录制的东财日线（`600519.SH`，120 根，`klt=101&fqt=1`）。
const KLINE_600519: &str =
    include_str!("../../../crates/roostbot-market/tests/fixtures/kline_600519_daily_120.json");

const INDICATORS: &str = "/api/v1/market-data/indicators/600519.SH";

fn test_settings(base_url: Option<&str>, market_disabled: bool) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::path::PathBuf::from("./data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: base_url.map(str::to_owned),
        market_disabled,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

// ------------------------------------------------------------ 原生 provider

/// 按 URL 片段回放录制响应的假传输：测试不碰外网。
#[derive(Debug)]
struct FakeTransport {
    routes: Vec<(&'static str, &'static str)>,
    urls: Mutex<Vec<String>>,
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
        if let Ok(mut urls) = self.urls.lock() {
            urls.push(url.to_owned());
        }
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

/// 原生模式（生产默认：没配 `ROOSTBOT_MARKET_BASE_URL`）。
fn native_app() -> Router {
    let transport = Arc::new(FakeTransport {
        routes: vec![("kline/get?secid=1.600519", KLINE_600519)],
        urls: Mutex::new(Vec::new()),
    });
    let provider = EastmoneyProvider::with_transport(transport, EastmoneyConfig::default());
    let state = AppState::builder(test_settings(None, false), None)
        .with_market_provider(Arc::new(provider))
        .build();
    roostbot_api::router(state)
}

/// 显式关掉原生数据源、又没配上游：503 语义（与 `market_data` 一致）。
fn unconfigured_app() -> Router {
    roostbot_api::router(AppState::new(test_settings(None, true), None))
}

// ------------------------------------------------------------ 假上游（代理模式）

#[derive(Clone)]
struct UpstreamState {
    body: Arc<Mutex<Value>>,
    uris: Arc<Mutex<Vec<String>>>,
    hits: Arc<AtomicUsize>,
}

struct FakeUpstream {
    base_url: String,
    state: UpstreamState,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_upstream(body: Value) -> FakeUpstream {
    let state = UpstreamState {
        body: Arc::new(Mutex::new(body)),
        uris: Arc::new(Mutex::new(Vec::new())),
        hits: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .fallback(upstream_handler)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假上游端口");
    let addr = listener.local_addr().expect("读取假上游地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假上游启动");
    });
    FakeUpstream {
        base_url: format!("http://{addr}"),
        state,
        task,
    }
}

async fn upstream_handler(State(state): State<UpstreamState>, uri: Uri) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut uris) = state.uris.lock() {
        uris.push(uri.to_string());
    }
    let body = state.body.lock().expect("上游响应锁未被毒化").clone();
    (StatusCode::OK, Json(body)).into_response()
}

/// 代理模式下上游的日线响应（`/daily/stocks/{symbol}` 的形状）。
fn daily_envelope(rows: &[Value]) -> Value {
    json!({
        "symbol": "600519.SH",
        "name": "贵州茅台",
        "currency": "CNY",
        "timezone": "Asia/Shanghai",
        "price_treatment": "adjusted",
        "count": rows.len(),
        "data": rows,
        "as_of": "2026-11-27T07:00:00.000Z",
    })
}

/// 连续 60 个交易日的日线行（从 2026-06-01 周一起，只为让周线分组可预期）。
fn synthetic_rows(count: usize) -> Vec<Value> {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 6, 1).expect("合法日期");
    (0..count)
        .map(|index| {
            let date = start + TimeDelta::days(i64::try_from(index).expect("小下标"));
            let close = 10.0 + f64::from(u32::try_from(index).expect("小下标")) * 0.1;
            json!({
                "time": 1_780_000_000_000i64 + i64::try_from(index).expect("小下标") * 86_400_000,
                "open": close - 0.05,
                "high": close + 0.2,
                "low": close - 0.2,
                "close": close,
                "volume": 1000 + i64::try_from(index).expect("小下标"),
                "time_iso": format!("{}T15:00:00+08:00", date.format("%Y-%m-%d")),
            })
        })
        .collect()
}

async fn proxy_app() -> (Router, FakeUpstream) {
    let upstream = spawn_upstream(daily_envelope(&synthetic_rows(60))).await;
    let state = AppState::new(test_settings(Some(&upstream.base_url), true), None);
    (roostbot_api::router(state), upstream)
}

// ------------------------------------------------------------ 工具

async fn call(app: &Router, uri: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .expect("构造请求"),
        )
        .await
        .expect("路由不应失败")
}

async fn json_body(response: Response) -> (StatusCode, HeaderMap, Value) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn as_array<'a>(value: &'a Value, name: &str) -> &'a Vec<Value> {
    value
        .get(name)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{name} 必须是数组：{value}"))
}

fn line<'a>(indicators: &'a Value, block: &str, name: &str) -> &'a Vec<Value> {
    as_array(
        indicators
            .get(block)
            .unwrap_or_else(|| panic!("缺少 {block}：{indicators}")),
        name,
    )
}

fn leading_nulls(series: &[Value]) -> usize {
    series.iter().take_while(|value| value.is_null()).count()
}

fn is_rfc3339(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some()
}

// ------------------------------------------------------------ 1. 原生模式（生产默认）

#[tokio::test]
async fn native_daily_is_served_with_aligned_indicators() {
    let app = native_app();
    let (status, headers, body) = json_body(call(&app, INDICATORS).await).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
        "指标响应必须是 JSON"
    );
    assert!(
        headers.get(header::WARNING).is_none(),
        "新鲜数据不该带 Warning"
    );

    // 形状按 ADR 0019 §6：顶层直接是 symbol/period/as_of/bars/indicators，没有 data 信封。
    assert_eq!(body["symbol"], "600519.SH");
    assert_eq!(body["period"], "1day");
    assert!(is_rfc3339(&body["as_of"]), "as_of 必须是 RFC 3339：{body}");
    assert!(body.get("data").is_none(), "指标响应不套 data 信封");

    let bars = as_array(&body, "bars");
    assert_eq!(bars.len(), 120, "录制的日线是 120 根");
    let first_bar = &bars[0];
    for key in ["t", "o", "h", "l", "c", "v"] {
        assert!(
            !first_bar[key].is_null(),
            "bars[0].{key} 不能为空：{first_bar}"
        );
    }
    let date = first_bar["t"].as_str().expect("t 是日期串");
    assert_eq!(date.len(), 10, "t 的形状是 YYYY-MM-DD：{date}");
    assert!(date.starts_with("2026-"), "{date}");
    // 最后一根是录制当天的数据（fixture 2026-11-27）。
    assert_eq!(bars[119]["t"], "2026-11-27");

    // 默认 7 条线，不含 OBV；每条都 120 长、前导 null 数符合口径。
    let indicators = &body["indicators"];
    let mut blocks: Vec<&String> = indicators
        .as_object()
        .expect("indicators 是对象")
        .keys()
        .collect();
    blocks.sort();
    assert_eq!(
        blocks,
        // `keys()` 已排序；`serde_json::Map` 默认是 BTreeMap，JSON 对象键序
        // 本来也不是契约。"MA" 是 "MACD" 的前缀，字典序在前。
        vec!["ATR", "BOLL", "EMA", "KDJ", "MA", "MACD", "RSI"],
        "默认集合是 ADR 的 7 条，不含 OBV"
    );

    let ma5 = line(indicators, "MA", "ma5");
    let ma10 = line(indicators, "MA", "ma10");
    let ma20 = line(indicators, "MA", "ma20");
    let ma60 = line(indicators, "MA", "ma60");
    let ema12 = line(indicators, "EMA", "ema12");
    let ema26 = line(indicators, "EMA", "ema26");
    let dif = line(indicators, "MACD", "dif");
    let dea = line(indicators, "MACD", "dea");
    let hist = line(indicators, "MACD", "hist");
    let k = line(indicators, "KDJ", "k");
    let d = line(indicators, "KDJ", "d");
    let j = line(indicators, "KDJ", "j");
    let rsi6 = line(indicators, "RSI", "rsi6");
    let rsi12 = line(indicators, "RSI", "rsi12");
    let rsi24 = line(indicators, "RSI", "rsi24");
    let upper = line(indicators, "BOLL", "upper");
    let mid = line(indicators, "BOLL", "mid");
    let lower = line(indicators, "BOLL", "lower");
    let atr14 = line(indicators, "ATR", "atr14");

    for (name, series) in [
        ("ma5", ma5),
        ("ma10", ma10),
        ("ma20", ma20),
        ("ma60", ma60),
        ("ema12", ema12),
        ("ema26", ema26),
        ("dif", dif),
        ("dea", dea),
        ("hist", hist),
        ("k", k),
        ("d", d),
        ("j", j),
        ("rsi6", rsi6),
        ("rsi12", rsi12),
        ("rsi24", rsi24),
        ("upper", upper),
        ("mid", mid),
        ("lower", lower),
        ("atr14", atr14),
    ] {
        assert_eq!(
            series.len(),
            bars.len(),
            "{name} 必须与 bars 等长（ADR 0019 §6）"
        );
    }

    assert_eq!(leading_nulls(ma5), 4);
    assert_eq!(leading_nulls(ma10), 9);
    assert_eq!(leading_nulls(ma20), 19);
    assert_eq!(leading_nulls(ma60), 59);
    assert_eq!(leading_nulls(ema26), 25);
    assert_eq!(leading_nulls(dif), 25);
    assert_eq!(leading_nulls(dea), 33);
    assert_eq!(leading_nulls(hist), 33);
    assert_eq!(leading_nulls(k), 8);
    assert_eq!(leading_nulls(rsi6), 6);
    assert_eq!(leading_nulls(rsi24), 24);
    assert_eq!(leading_nulls(mid), 19);
    assert_eq!(leading_nulls(atr14), 13);

    // 前导是 null 而不是 0：MA5 第一根不能是 0（那会被前端画成"均线贴地"）。
    assert_eq!(ma5[0], Value::Null);
    // 数值抽查：MA5 第 5 根 = 前 5 根收盘的均值。
    let expected: f64 = bars[..5]
        .iter()
        .map(|bar| bar["c"].as_f64().expect("收盘价"))
        .sum::<f64>()
        / 5.0;
    let actual = ma5[4].as_f64().expect("MA5 第 5 根有值");
    assert!(
        (actual - expected).abs() < 1e-9,
        "MA5 与手算不一致：{actual} vs {expected}"
    );
}

// ------------------------------------------------------------ 2. 代理模式 + 周期重采样

#[tokio::test]
async fn weekly_period_resamples_daily_bars() {
    let (app, upstream) = proxy_app().await;
    let (status, headers, body) =
        json_body(call(&app, &format!("{INDICATORS}?period=1week&days=250")).await).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["period"], "1week");
    assert_eq!(body["symbol"], "600519.SH");
    assert!(is_rfc3339(&body["as_of"]));

    // days 原样透传给上游（重取数，不在端点里偷偷改成别的值）。
    let uris = upstream.state.uris.lock().expect("请求记录锁").clone();
    assert!(
        uris.iter().any(|uri| uri.contains("days=250")),
        "days 必须透传给日线上游：{uris:?}"
    );

    // 2026-06-01 是周一，60 个连续交易日 → 9 个 ISO 周（最后一根是残周）。
    let bars = as_array(&body, "bars");
    assert_eq!(bars.len(), 9, "60 个连续自然日重新采样成 9 根周线：{body}");
    // 第一根周线：开取首、高取最大、收取末（index 6 → 收盘 10.6）、量求和。
    assert_eq!(bars[0]["t"], "2026-06-07");
    assert!((bars[0]["o"].as_f64().expect("o") - 9.95).abs() < 1e-9);
    let expected_high = (0..7)
        .map(|index| 10.0 + f64::from(index) * 0.1 + 0.2)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!((bars[0]["h"].as_f64().expect("h") - expected_high).abs() < 1e-9);
    assert!((bars[0]["c"].as_f64().expect("c") - 10.6).abs() < 1e-9);
    assert!((bars[0]["v"].as_f64().expect("v") - 7021.0).abs() < 1e-9);

    // 指标算在重采样后的周线上：等长 + MA5 只剩后 5 根（9 根周线）。
    let indicators = &body["indicators"];
    let ma5 = line(indicators, "MA", "ma5");
    assert_eq!(ma5.len(), 9);
    assert_eq!(leading_nulls(ma5), 4);
    assert_eq!(line(indicators, "MACD", "dif").len(), 9);
    assert_eq!(
        leading_nulls(line(indicators, "BOLL", "mid")),
        9,
        "9 根周线不够 BOLL20 预热，整列 null 而不是截断"
    );
    assert!(
        headers.get(header::WARNING).is_none(),
        "新鲜数据不该带 Warning"
    );
}

#[tokio::test]
async fn periods_selects_only_requested_lines() {
    let (app, _upstream) = proxy_app().await;
    let (status, _, body) =
        json_body(call(&app, &format!("{INDICATORS}?periods=MACD,RSI,OBV")).await).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let indicators = &body["indicators"];
    let mut blocks: Vec<&String> = indicators
        .as_object()
        .expect("indicators 是对象")
        .keys()
        .collect();
    blocks.sort();
    assert_eq!(blocks, vec!["MACD", "OBV", "RSI"], "只回请求的线");
    assert_eq!(
        line(indicators, "OBV", "obv").len(),
        as_array(&body, "bars").len()
    );
    assert_eq!(
        leading_nulls(line(indicators, "OBV", "obv")),
        0,
        "OBV 首根就是 0"
    );
}

// ------------------------------------------------------------ 3. 参数校验（400）

#[tokio::test]
async fn invalid_query_is_400_bad_request() {
    let (app, upstream) = proxy_app().await;
    for query in [
        "period=1min",
        "periods=MA,FOO",
        "periods=,",
        "days=abc",
        "days=0",
        "days=1001",
    ] {
        let (status, _, body) = json_body(call(&app, &format!("{INDICATORS}?{query}")).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "?{query} 必须 400：{body}");
        assert_eq!(
            body["detail"]["code"], "bad_request",
            "?{query} 的 code 必须是 bad_request：{body}"
        );
        assert!(
            body["detail"]["message"]
                .as_str()
                .is_some_and(|raw| !raw.is_empty()),
            "?{query} 要给出人能读的原因：{body}"
        );
        assert!(body.get("indicators").is_none(), "400 不能带指标数据");
    }
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        0,
        "参数非法时不该打上游"
    );
}

// ------------------------------------------------------------ 4. 未配置上游（503）

#[tokio::test]
async fn unconfigured_market_is_503_not_empty_bars() {
    let app = unconfigured_app();
    let (status, _, body) = json_body(call(&app, INDICATORS).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"]["code"], "market_unconfigured");
    assert!(
        body.get("bars").is_none(),
        "没数据时必须报错，不能返回空 bars：{body}"
    );
}

// ------------------------------------------------------------ 5. 未知标的（404）

#[tokio::test]
async fn unknown_symbol_is_404() {
    let app = native_app();
    let (status, _, body) =
        json_body(call(&app, "/api/v1/market-data/indicators/999999.SH").await).await;
    // 假传输对没录制的 url 回 404 → provider 报 NotFound → 404。
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// ------------------------------------------------------------ 6. 契约表

#[tokio::test]
async fn indicators_route_is_in_the_contract_dump() {
    // `--dump-routes` 与 router 同源（routes::all_routes），这里用同一张表断言
    // 新路由确实进了 dump，避免"实现了但契约清单里没有"。
    let declared: Vec<String> = roostbot_api::routes::all_routes()
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    assert!(
        declared
            .iter()
            .any(|entry| entry == "GET /api/v1/market-data/indicators/{symbol}"),
        "指标路由必须在路由表里：{declared:?}"
    );
}

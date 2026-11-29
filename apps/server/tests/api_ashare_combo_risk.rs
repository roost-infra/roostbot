//! #172 的 `GET /api/v1/market-data/ashare/combo-risk` 契约测试。
//!
//! 覆盖验收点：
//! - 200 的形状：`{window, benchmark, weights, items, portfolio, concentration,
//!   matrix, as_of, stale, source}`，扁平对象（与其它 `/ashare/*` 一致）；
//! - 等权默认 + 自定义 `weights` 归一化；`benchmark` 默认 `000300.SH`；
//! - 数值口径：波动 / 回撤 / Sharpe / Beta 与手算一致（2 只样例 A ±10%、
//!   B ±20%、基准 = B）；
//! - 相关矩阵对称、对角 1；
//! - 对齐后历史 < 60 个交易日 → 422 `insufficient_history`（带最小 / 实际天数）；
//! - 参数非法 → 400 `bad_request`（不静默夹到边界）；
//! - 5 分钟缓存：第二次命中 `source: "cache"`，不再访问上游；
//! - 上游失败但有过期缓存 → 200 + `stale: true` + `Warning: 110`；
//! - 原生 provider 与代理模式（配了 `ROOSTBOT_MARKET_BASE_URL`）两条链路。
//!
//! 关键响应头：`content-type` 必须是 JSON；stale 数据要带 `Warning: 110`。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::{DateTime, NaiveDate, TimeDelta};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings};
use roostbot_market::{
    EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport, MarketError as ProviderError,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const PATH: &str = "/api/v1/market-data/ashare/combo-risk";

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

// ------------------------------------------------------------ 假传输（原生模式）

/// 按 URL 片段回放日线响应；`failing` 置位后所有请求失败（验证 stale 降级）。
#[derive(Debug)]
struct FakeTransport {
    routes: Vec<(String, String)>,
    urls: Mutex<Vec<String>>,
    failing: Mutex<bool>,
}

impl FakeTransport {
    fn new(routes: Vec<(String, String)>) -> Self {
        Self {
            routes,
            urls: Mutex::new(Vec::new()),
            failing: Mutex::new(false),
        }
    }

    fn hit_count(&self) -> usize {
        self.urls.lock().map_or(0, |urls| urls.len())
    }

    fn set_failing(&self, failing: bool) {
        if let Ok(mut state) = self.failing.lock() {
            *state = failing;
        }
    }
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, ProviderError> {
        if let Ok(mut urls) = self.urls.lock() {
            urls.push(url.to_owned());
        }
        let failing = self.failing.lock().is_ok_and(|state| *state);
        if failing {
            return Err(ProviderError::upstream("假上游故障"));
        }
        for (needle, body) in &self.routes {
            if url.contains(needle.as_str()) {
                return Ok(HttpResponse {
                    status: 200,
                    body: body.clone().into_bytes(),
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

// ------------------------------------------------------------ 夹具

/// 用「日收益序列」造日线：首日 100，之后逐日按收益复利。
fn kline_payload(name: &str, returns: &[f64]) -> String {
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).expect("合法日期");
    let mut close = 100.0;
    let mut lines = vec![kline_line(start, close)];
    for (index, value) in returns.iter().enumerate() {
        close *= 1.0 + value;
        let date = start + TimeDelta::days(i64::try_from(index + 1).expect("小下标"));
        lines.push(kline_line(date, close));
    }
    serde_json::to_string(&json!({
        "data": { "f58": name, "klines": lines },
    }))
    .expect("序列化 kline 响应")
}

/// 东财 kline 一行：`日期,开,收,高,低,量,额`（`parse_kline_line` 的顺序）。
fn kline_line(date: NaiveDate, close: f64) -> String {
    format!(
        "{},{close},{close},{close},{close},1000,100000",
        date.format("%Y-%m-%d")
    )
}

fn repeat(pattern: &[f64], times: usize) -> Vec<f64> {
    pattern
        .iter()
        .copied()
        .cycle()
        .take(pattern.len() * times)
        .collect()
}

/// 2 只样例 + 基准的日线路由（secid 由服务端后缀规则解析）。
fn native_routes(
    returns_a: &[f64],
    returns_b: &[f64],
    returns_benchmark: &[f64],
) -> Vec<(String, String)> {
    vec![
        (
            "kline/get?secid=1.600519".to_owned(),
            kline_payload("贵州茅台", returns_a),
        ),
        (
            "kline/get?secid=0.000001".to_owned(),
            kline_payload("平安银行", returns_b),
        ),
        (
            "kline/get?secid=1.000300".to_owned(),
            kline_payload("沪深300", returns_benchmark),
        ),
    ]
}

/// 正常样例：A 日收益 ±1%、B ±2%、基准 = B（60 个收益 = 61 个收盘价）。
fn healthy_routes() -> Vec<(String, String)> {
    native_routes(
        &repeat(&[0.01, -0.01], 30),
        &repeat(&[0.02, -0.02], 30),
        &repeat(&[0.02, -0.02], 30),
    )
}

fn native_app<F>(ttl: Duration, routes: F) -> (Router, Arc<FakeTransport>)
where
    F: FnOnce() -> Vec<(String, String)>,
{
    let transport = Arc::new(FakeTransport::new(routes()));
    let provider = EastmoneyProvider::with_transport(
        transport.clone(),
        EastmoneyConfig {
            // The knob is the harness's cache lifetime for both layers: the
            // per-symbol daily reader caches too, so leaving it at the default
            // would keep the stale-degradation test from ever reaching upstream.
            combo_risk_ttl: ttl,
            daily_ttl: ttl,
            ..EastmoneyConfig::default()
        },
    );
    let state = AppState::builder(test_settings(None, false), None)
        .with_market_provider(Arc::new(provider))
        .build();
    (roostbot_api::router(state), transport)
}

fn unconfigured_app() -> Router {
    roostbot_api::router(AppState::new(test_settings(None, true), None))
}

// ------------------------------------------------------------ 假上游（代理模式）

#[derive(Clone)]
struct UpstreamState {
    body: Value,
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
        body,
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
    (StatusCode::OK, Json(state.body.clone())).into_response()
}

async fn proxy_app() -> (Router, FakeUpstream) {
    let upstream = spawn_upstream(json!({
        "as_of": "2026-11-28T15:00:00+08:00",
        "window": 120,
        "benchmark": "000300.SH",
        "weights": [0.5, 0.5],
        "items": [],
        "portfolio": {"volatility": 0.18},
        "concentration": {"top1": 0.5, "top3": 1.0, "hhi": 0.5},
        "matrix": {"symbols": [], "corr": []},
    }))
    .await;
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

fn approx(left: f64, right: f64) {
    assert!(
        (left - right).abs() < 1e-9,
        "期望 {right}，实际 {left}（差 {}）",
        (left - right).abs()
    );
}

fn f64_of(value: &Value) -> f64 {
    value
        .as_f64()
        .unwrap_or_else(|| panic!("应为数值：{value}"))
}

fn is_rfc3339(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some()
}

// ------------------------------------------------------------ 1. 形状 + 口径

#[tokio::test]
async fn combo_risk_returns_the_pinned_shape_and_golden_values() {
    let (app, transport) = native_app(Duration::from_secs(300), healthy_routes);
    let (status, headers, body) =
        json_body(call(&app, &format!("{PATH}?symbols=600519.SH,000001.SZ")).await).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "content-type 必须是 JSON"
    );
    assert!(is_rfc3339(&body["as_of"]), "as_of 必须是 RFC 3339：{body}");
    assert_eq!(body["stale"], json!(false));
    assert_eq!(body["source"], json!("eastmoney"));
    assert_eq!(body["window"], json!(120));
    assert_eq!(body["benchmark"], json!("000300.SH"));
    assert_eq!(body["weights"], json!([0.5, 0.5]));

    // 标的结果：顺序 = 请求顺序，字段齐全。
    let items = body["items"].as_array().expect("items 数组");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["symbol"], json!("600519.SH"));
    assert_eq!(items[0]["name"], json!("贵州茅台"));
    assert_eq!(items[0]["weight"], json!(0.5));
    assert_eq!(items[1]["symbol"], json!("000001.SZ"));
    for field in ["volatility", "max_drawdown", "sharpe", "beta"] {
        assert!(
            items[0][field].as_f64().is_some(),
            "items[0].{field} 应为数值：{body}"
        );
    }

    // 手算口径：A 日收益 ±1%、B ±2%、基准 = B。样本 60 个收益。
    let a_vol = f64_of(&items[0]["volatility"]);
    approx(a_vol, (252.0 * 60.0 * 0.0001 / 59.0_f64).sqrt());
    approx(f64_of(&items[0]["beta"]), 0.5);
    approx(f64_of(&items[1]["beta"]), 1.0);
    // A 的净值峰值 1.01，30 个「+1%/−1%」循环后回撤 = 0.9999^30 / 1.01 − 1。
    approx(
        f64_of(&items[0]["max_drawdown"]),
        0.9999_f64.powi(30) / 1.01 - 1.0,
    );

    // 组合（等权）日收益 = 1.5 × A（±1.5%），对基准（2 × A）Beta = 0.75。
    approx(f64_of(&body["portfolio"]["beta"]), 0.75);
    approx(
        f64_of(&body["portfolio"]["volatility"]),
        (252.0 * 60.0 * 0.000_225 / 59.0_f64).sqrt(),
    );
    // 净值峰值 1.015（第一个 +1.5% 之后），每对「+1.5%/−1.5%」乘 1.015×0.985；
    // 60 个收益后回撤 = 0.999775^30 / 1.015 − 1。
    approx(
        f64_of(&body["portfolio"]["max_drawdown"]),
        0.999_775_f64.powi(30) / 1.015 - 1.0,
    );

    // 集中度：等权 2 只。
    approx(f64_of(&body["concentration"]["top1"]), 0.5);
    approx(f64_of(&body["concentration"]["top3"]), 1.0);
    approx(f64_of(&body["concentration"]["hhi"]), 0.5);

    // 相关矩阵：对称、对角 1、B = 2A → 相关系数 1。
    let matrix = &body["matrix"];
    assert_eq!(matrix["symbols"], json!(["600519.SH", "000001.SZ"]));
    let corr = matrix["corr"].as_array().expect("corr 数组");
    assert_eq!(corr.len(), 2);
    assert_eq!(corr[0].as_array().map(Vec::len), Some(2));
    approx(f64_of(&corr[0][0]), 1.0);
    approx(f64_of(&corr[1][1]), 1.0);
    assert_eq!(corr[0][1], corr[1][0], "矩阵必须对称");
    approx(f64_of(&corr[0][1]), 1.0);

    // 一次请求只打 3 次日线（2 只 + 基准），不乱扇出。
    assert_eq!(transport.hit_count(), 3);
}

#[tokio::test]
async fn custom_weights_are_normalized_and_echoed() {
    let (app, _transport) = native_app(Duration::from_secs(300), healthy_routes);
    let (status, _, body) = json_body(
        call(
            &app,
            &format!("{PATH}?symbols=600519.SH,000001.SZ&weights=3,1&days=250"),
        )
        .await,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["window"], json!(250));
    assert_eq!(body["weights"], json!([0.75, 0.25]));
    let items = body["items"].as_array().expect("items 数组");
    approx(f64_of(&items[0]["weight"]), 0.75);
    approx(f64_of(&items[1]["weight"]), 0.25);
    // 组合收益 = 0.75A + 0.25B = 1.25A；对基准 2A 的 Beta = 1.25×2/4。
    approx(f64_of(&body["portfolio"]["beta"]), 0.625);
    approx(f64_of(&body["concentration"]["top1"]), 0.75);
    approx(f64_of(&body["concentration"]["hhi"]), 0.625);
}

/// 组合里恰好也有基准同代码的标的：基准按"最后追加的那次请求"识别，
/// 不能按代码相等把它从组合里删掉。
#[tokio::test]
async fn a_holding_with_the_benchmark_code_stays_in_the_portfolio() {
    let (app, _transport) = native_app(Duration::from_secs(300), healthy_routes);
    let (status, _, body) = json_body(
        call(
            &app,
            &format!("{PATH}?symbols=000300.SH,600519.SH&weights=9,1"),
        )
        .await,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().expect("items 数组");
    assert_eq!(items.len(), 2, "组合成员不能被基准角色吞掉：{body}");
    assert_eq!(items[0]["symbol"], json!("000300.SH"));
    assert_eq!(items[1]["symbol"], json!("600519.SH"));
    approx(f64_of(&items[0]["weight"]), 0.9);
    approx(f64_of(&items[1]["weight"]), 0.1);
    assert_eq!(body["benchmark"], json!("000300.SH"));
    assert_eq!(body["matrix"]["symbols"], json!(["000300.SH", "600519.SH"]));
}

// ------------------------------------------------------------ 2. 历史不足 → 422

#[tokio::test]
async fn insufficient_history_is_422_with_a_clear_code() {
    // 只有 40 个收益 = 41 个收盘价，低于 60 日门槛。
    let routes = native_routes(
        &repeat(&[0.01, -0.01], 20),
        &repeat(&[0.02, -0.02], 20),
        &repeat(&[0.02, -0.02], 20),
    );
    let (app, _transport) = native_app(Duration::from_secs(300), || routes);
    let (status, _, body) =
        json_body(call(&app, &format!("{PATH}?symbols=600519.SH,000001.SZ")).await).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let detail = &body["detail"];
    assert_eq!(detail["code"], json!("insufficient_history"));
    assert_eq!(detail["minimum_days"], json!(60));
    assert_eq!(detail["available_days"], json!(41));
    assert!(
        detail["message"]
            .as_str()
            .is_some_and(|message| message.contains("60")),
        "错误信息必须说清楚门槛：{body}"
    );
}

// ------------------------------------------------------------ 3. 参数非法 → 400

#[tokio::test]
async fn bad_parameters_are_400_bad_request() {
    let (app, _transport) = native_app(Duration::from_secs(300), healthy_routes);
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
    let uris = [
        PATH.to_string(),
        format!("{PATH}?symbols=600519.SH,600519.SH"),
        format!("{PATH}?symbols=600519.SH,000001.SZ&weights=1"),
        format!("{PATH}?symbols=600519.SH,000001.SZ&weights=1,-1"),
        format!("{PATH}?symbols=600519.SH,000001.SZ&weights=0,0"),
        format!("{PATH}?symbols=600519.SH,000001.SZ&weights=1e308,1e308"),
        format!("{PATH}?symbols=600519.SH%26extra=1"),
        format!("{PATH}?symbols=600519.SH&benchmark=000300.SH%26extra=1"),
        format!("{PATH}?symbols=600519.SH&days=59"),
        format!("{PATH}?symbols=600519.SH&days=251"),
        format!("{PATH}?symbols=600519.SH&days=abc"),
        format!("{PATH}?symbols={eleven}"),
    ];
    for uri in uris {
        let (status, _, body) = json_body(call(&app, &uri).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} → {body}");
        assert_eq!(
            body["detail"]["code"],
            json!("bad_request"),
            "{uri} → {body}"
        );
    }
}

// ------------------------------------------------------------ 4. 缓存 / stale

#[tokio::test]
async fn answers_are_cached_for_five_minutes() {
    let (app, transport) = native_app(Duration::from_secs(300), healthy_routes);
    let uri = format!("{PATH}?symbols=600519.SH,000001.SZ");
    let (first_status, _, first) = json_body(call(&app, &uri).await).await;
    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(first["source"], json!("eastmoney"));
    assert_eq!(transport.hit_count(), 3);

    let (second_status, _, second) = json_body(call(&app, &uri).await).await;
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(second["source"], json!("cache"), "第二次应命中缓存");
    assert_eq!(second["stale"], json!(false));
    assert_eq!(second["as_of"], first["as_of"], "缓存保留原始数据时间");
    assert_eq!(transport.hit_count(), 3, "命中缓存不再访问上游");
}

#[tokio::test]
async fn upstream_failure_degrades_to_stale_with_the_warning_header() {
    // TTL 0：第一次写入即过期，第二次上游失败时可降级为 stale。
    let (app, transport) = native_app(Duration::ZERO, healthy_routes);
    let uri = format!("{PATH}?symbols=600519.SH,000001.SZ");
    let (first_status, _, first) = json_body(call(&app, &uri).await).await;
    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(first["stale"], json!(false));

    transport.set_failing(true);
    let (status, headers, stale) = json_body(call(&app, &uri).await).await;
    assert_eq!(status, StatusCode::OK, "{stale}");
    assert_eq!(stale["stale"], json!(true));
    assert_eq!(stale["source"], json!("stale_cache"));
    assert_eq!(stale["as_of"], first["as_of"], "stale 保留原始数据时间");
    assert_eq!(
        headers
            .get(header::WARNING)
            .and_then(|value| value.to_str().ok()),
        Some("110 - \"Response is stale\"")
    );
    assert_eq!(stale["items"], first["items"], "数值不因降级而改变");
}

#[tokio::test]
async fn upstream_failure_without_cache_is_502() {
    let (app, transport) = native_app(Duration::from_secs(300), healthy_routes);
    transport.set_failing(true);
    let (status, _, body) =
        json_body(call(&app, &format!("{PATH}?symbols=600519.SH,000001.SZ")).await).await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "没有缓存时上游失败是 502：{body}"
    );
    assert_eq!(body["detail"]["code"], json!("upstream_unavailable"));
}

#[tokio::test]
async fn unknown_symbol_is_404() {
    let (app, _transport) = native_app(Duration::from_secs(300), healthy_routes);
    let (status, _, body) = json_body(call(&app, &format!("{PATH}?symbols=999999.SH")).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// ------------------------------------------------------------ 5. 两条取数链路

#[tokio::test]
async fn unconfigured_market_is_503_not_an_empty_object() {
    let (status, _, body) =
        json_body(call(&unconfigured_app(), &format!("{PATH}?symbols=600519.SH")).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["detail"]["code"], json!("market_unconfigured"));
}

#[tokio::test]
async fn proxy_mode_forwards_the_path_query_and_caches() {
    let (app, upstream) = proxy_app().await;
    let uri = format!("{PATH}?symbols=600519.SH,000001.SZ");
    let (status, _, body) = json_body(call(&app, &uri).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], json!("upstream"));
    assert_eq!(body["window"], json!(120));
    assert!(is_rfc3339(&body["as_of"]));
    assert_eq!(upstream.state.hits.load(Ordering::SeqCst), 1);

    let forwarded = match upstream.state.uris.lock() {
        Ok(uris) => uris.clone(),
        Err(_) => Vec::new(),
    };
    assert_eq!(forwarded.len(), 1);
    assert!(
        forwarded[0].contains(PATH),
        "必须转发到同名路径：{forwarded:?}"
    );
    assert!(
        forwarded[0].contains("symbols=600519.SH,000001.SZ"),
        "symbols 原样转发：{forwarded:?}"
    );
    assert!(
        forwarded[0].contains("benchmark=000300.SH"),
        "默认基准要显式转发：{forwarded:?}"
    );

    // 5 分钟缓存：代理层同一请求第二次不再访问上游。
    let (second_status, _, second) = json_body(call(&app, &uri).await).await;
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(second["source"], json!("cache"));
    assert_eq!(upstream.state.hits.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------------------ 6. 契约表

#[tokio::test]
async fn combo_risk_route_is_in_the_contract_dump() {
    let declared: Vec<String> = roostbot_api::routes::all_routes()
        .map(|route| format!("{} {}", route.method, route.path))
        .collect();
    assert!(
        declared
            .iter()
            .any(|entry| entry == "GET /api/v1/market-data/ashare/combo-risk"),
        "组合风险路由必须在路由表里：{declared:?}"
    );
}

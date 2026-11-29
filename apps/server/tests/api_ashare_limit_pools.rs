//! HTTP 契约测试：A 股 P1-A 三条端点（ADR 0030 / #173），离网。
//!
//! 用**注入的假 provider** + 默认内存 store 构造 `AppState`：网络一次都不打。
//! 覆盖验收点：
//! - `limit-pools` 缺省 kind=up；实时响应按 `date` 写穿内存 store（同 kind 整组替换）；
//! - 显式 `date` 只读本地历史：无行 → 404 `pool_history_unavailable`，未来日期 / 格式
//!   非法 / 未知 kind → 400；
//! - `unusual` 的 `type` 解析与过滤、`limit` 默认 50 / 上限 200、非法值 400；
//! - `sentiment` 的口径自洽（seal_rate / promotion_rate / premium / losing_effect /
//!   board_distribution / max_boards / trend 顺序），空池 → null 不补 0；
//! - stale → 200 + `Warning: 110`；provider 默认实现 → 501 `ashare_unavailable`；
//!   上游失败无 stale → 502 `upstream_unavailable`。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings};
use roostbot_market::{
    BarsQuery, InstrumentKind, LimitPoolKind, MarketError as ProviderError, MarketProvider,
    ProviderHealth, SnapshotKind, UnusualKind,
};
use roostbot_store::SentimentRow;
use serde_json::{Value, json};
use tower::ServiceExt;

const STALE_WARNING: &str = "110 - \"Response is stale\"";

// ------------------------------------------------------------ 假 provider

/// 可改写的假响应：`None` 表示"该能力不可用"（与 trait 默认实现同一个 501 错误）。
#[derive(Debug, Default)]
struct FakeResponses {
    up: Option<Value>,
    down: Option<Value>,
    broken: Option<Value>,
    previous: Option<Value>,
    unusual: Option<Value>,
    /// 所有池子 / 异动调用都返回上游 5xx（模拟无 stale 可回）。
    upstream_error: bool,
}

#[derive(Debug, Default)]
struct FakeProvider {
    responses: Mutex<FakeResponses>,
    calls: Mutex<Vec<String>>,
}

impl FakeProvider {
    fn new() -> Self {
        Self::default()
    }

    fn set_limit_pools(&self, kind: LimitPoolKind, body: Value) {
        let mut responses = self.responses.lock().expect("假响应锁未被毒化");
        match kind {
            LimitPoolKind::Up => responses.up = Some(body),
            LimitPoolKind::Down => responses.down = Some(body),
            LimitPoolKind::Broken => responses.broken = Some(body),
            LimitPoolKind::Previous => responses.previous = Some(body),
        }
    }

    fn set_previous(&self, body: Value) {
        self.set_limit_pools(LimitPoolKind::Previous, body);
    }

    fn set_unusual(&self, body: Value) {
        self.responses.lock().expect("假响应锁未被毒化").unusual = Some(body);
    }

    fn set_upstream_error(&self, fail: bool) {
        self.responses
            .lock()
            .expect("假响应锁未被毒化")
            .upstream_error = fail;
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("调用记录锁未被毒化").clone()
    }
}

fn upstream_error() -> ProviderError {
    ProviderError::Upstream {
        status: Some(502),
        message: "假上游挂了".to_owned(),
    }
}

#[async_trait]
impl MarketProvider for FakeProvider {
    async fn market_status(&self) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn snapshots(
        &self,
        _kind: SnapshotKind,
        _symbols: &[String],
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn intraday(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _interval: &str,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn daily(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _days: u32,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn bars(&self, _instrument: &str, _query: &BarsQuery) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn details(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _limit: u32,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn daily_range(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn names(&self, _symbols: &[String]) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    fn health(&self) -> ProviderHealth {
        ProviderHealth::default()
    }

    async fn overview(&self, _kind: InstrumentKind, _symbol: &str) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn analyst_data(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn earnings_calendar(
        &self,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn ashare_limit_pools(&self, kind: LimitPoolKind) -> Result<Value, ProviderError> {
        self.calls
            .lock()
            .expect("调用记录锁未被毒化")
            .push(format!("limit_pools:{}", kind.as_str()));
        let responses = self.responses.lock().expect("假响应锁未被毒化");
        if responses.upstream_error {
            return Err(upstream_error());
        }
        match kind {
            LimitPoolKind::Up => responses.up.clone(),
            LimitPoolKind::Down => responses.down.clone(),
            LimitPoolKind::Broken => responses.broken.clone(),
            LimitPoolKind::Previous => responses.previous.clone(),
        }
        .ok_or_else(unavailable)
    }

    async fn ashare_yesterday_limit_up_pool(&self) -> Result<Value, ProviderError> {
        self.calls
            .lock()
            .expect("调用记录锁未被毒化")
            .push("yesterday".to_owned());
        let responses = self.responses.lock().expect("假响应锁未被毒化");
        if responses.upstream_error {
            return Err(upstream_error());
        }
        responses.previous.clone().ok_or_else(unavailable)
    }

    async fn ashare_unusual(
        &self,
        kinds: &[UnusualKind],
        limit: usize,
    ) -> Result<Value, ProviderError> {
        let slugs: Vec<&str> = kinds.iter().map(|kind| kind.slug()).collect();
        self.calls
            .lock()
            .expect("调用记录锁未被毒化")
            .push(format!("unusual:{}:{limit}", slugs.join(",")));
        let responses = self.responses.lock().expect("假响应锁未被毒化");
        if responses.upstream_error {
            return Err(upstream_error());
        }
        responses.unusual.clone().ok_or_else(unavailable)
    }
}

/// 与 `MarketProvider` 的默认实现同一个 501 错误（`ashare_unavailable`）。
fn unavailable() -> ProviderError {
    roostbot_market::ashare_unavailable()
}

// ------------------------------------------------------------ 夹具

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-test-ashare"),
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

fn app_with(provider: Arc<FakeProvider>) -> (AppState, axum::Router) {
    let state = AppState::builder(test_settings(), None)
        .with_market_provider(provider)
        .build();
    (state.clone(), roostbot_api::router(state))
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, HeaderMap, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .expect("构造请求"),
        )
        .await
        .expect("路由不应 panic");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("响应体是 JSON")
    };
    (status, headers, body)
}

fn warning(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::WARNING)
        .and_then(|value| value.to_str().ok())
}

fn assert_close(actual: &Value, expected: f64) {
    let actual = actual
        .as_f64()
        .unwrap_or_else(|| panic!("不是数字：{actual}"));
    assert!(
        (actual - expected).abs() < 1e-9,
        "期望 {expected}，实际 {actual}"
    );
}

/// 路由层把比率统一到 4 位小数（与 ADR 0030 §2.3 同口径）。
fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

// ------------------------------------------------------------ 响应体构造

fn up_item(symbol: &str, name: &str, boards: i32, change_pct: f64) -> Value {
    json!({
        "symbol": symbol,
        "name": name,
        "market": 0,
        "price": 15.27,
        "change_pct": change_pct,
        "amount": 367_498_032.0,
        "turnover_rate": 1.513,
        "float_market_cap": 24_289_128_459.15,
        "total_market_cap": 24_410_877_314.4,
        "boards": boards,
        "first_seal_time": "09:25:00",
        "last_seal_time": "09:25:00",
        "seal_amount": 424_882_115.0,
        "broken_times": 0,
        "limit_price": Value::Null,
        "amplitude": Value::Null,
        "pe_ratio": Value::Null,
        "industry": "IT服务Ⅱ",
        "limit_stat": { "days": boards, "times": boards },
    })
}

fn pool_item(symbol: &str, name: &str, change_pct: f64) -> Value {
    json!({
        "symbol": symbol,
        "name": name,
        "market": 0,
        "price": 3.21,
        "change_pct": change_pct,
        "boards": 1,
    })
}

#[allow(clippy::needless_pass_by_value)] // 测试构造：json! 需要拥有 items
fn pool_body(kind: &str, date: &str, items: Vec<Value>) -> Value {
    json!({
        "as_of": "2026-11-27T15:00:00+08:00",
        "stale": false,
        "source": "eastmoney",
        "kind": kind,
        "date": date,
        "requested_date": "2026-11-29",
        "count": items.len(),
        "items": items,
    })
}

#[allow(clippy::needless_pass_by_value)] // 测试构造：json! 需要拥有 items
fn unusual_body(types: &[&str], items: Vec<Value>) -> Value {
    json!({
        "as_of": "2026-11-29T10:12:31+08:00",
        "stale": false,
        "source": "eastmoney",
        "types": types,
        "count": items.len(),
        "items": items,
    })
}

fn unusual_item(symbol: &str, slug: &str, code: u32) -> Value {
    json!({
        "time": "14:55:30",
        "symbol": symbol,
        "name": "金新农",
        "type": slug,
        "type_code": code,
        "info": "988400,4.87000,-0.086304,4813508.00",
    })
}

fn date(text: &str) -> chrono::NaiveDate {
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("合法日期")
}

fn as_of(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("合法 RFC 3339")
        .with_timezone(&chrono::Utc)
}

// ------------------------------------------------------------ 1. limit-pools 实时

/// 实时模式：默认 kind=up，按响应 `date` 写穿 store，返回上游扁平形状。
#[tokio::test]
async fn live_limit_pools_writes_through_and_returns_the_upstream_shape() {
    let provider = Arc::new(FakeProvider::new());
    provider.set_limit_pools(
        LimitPoolKind::Up,
        pool_body(
            "up",
            "2026-11-27",
            vec![
                up_item("000158.SZ", "常山北明", 2, 10.0144),
                up_item("600519.SH", "贵州茅台", 1, 9.9981),
            ],
        ),
    );
    let (state, app) = app_with(provider.clone());

    let (status, headers, body) = get(&app, "/api/v1/market-data/ashare/limit-pools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "up", "缺省 kind 必须是 up：{body}");
    assert_eq!(body["date"], "2026-11-27");
    assert_eq!(body["requested_date"], "2026-11-29");
    assert_eq!(body["count"], 2);
    assert_eq!(body["stale"], false);
    assert_eq!(body["source"], "eastmoney");
    assert_eq!(body["items"][0]["symbol"], "000158.SZ");
    assert_eq!(body["items"][0]["boards"], 2);
    assert_eq!(body["items"][0]["limit_stat"]["times"], 2);
    assert_eq!(warning(&headers), None, "非 stale 不应带 Warning");
    assert_eq!(provider.calls(), ["limit_pools:up"]);

    // 写穿：本地历史里有这两行。
    let rows = state
        .stores
        .market
        .limit_pool_rows("up", date("2026-11-27"))
        .await
        .expect("读内存历史");
    assert_eq!(rows.len(), 2, "实时结果必须写穿历史");
    assert_eq!(rows[0].symbol, "000158.SZ", "boards 降序 → 2 板在前");
    assert_eq!(rows[0].pool_date, date("2026-11-27"));
    assert_eq!(rows[0].kind, "up");

    // 同 (date, kind) 再取一次：整组替换，不能残留上一批成员。
    provider.set_limit_pools(
        LimitPoolKind::Up,
        pool_body(
            "up",
            "2026-11-27",
            vec![up_item("000001.SZ", "平安银行", 1, 9.99)],
        ),
    );
    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/limit-pools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = state
        .stores
        .market
        .limit_pool_rows("up", date("2026-11-27"))
        .await
        .expect("读内存历史");
    assert_eq!(rows.len(), 1, "同日同 kind 必须整组替换：{rows:?}");
    assert_eq!(rows[0].symbol, "000001.SZ");
}

/// `kind=down` / `kind=broken` 走对应 provider 方法，响应原样透传。
#[tokio::test]
async fn limit_pools_kind_selects_the_right_pool() {
    let provider = Arc::new(FakeProvider::new());
    provider.set_limit_pools(
        LimitPoolKind::Down,
        pool_body(
            "down",
            "2026-11-27",
            vec![pool_item("000002.SZ", "万科A", -10.0)],
        ),
    );
    provider.set_limit_pools(
        LimitPoolKind::Broken,
        pool_body(
            "broken",
            "2026-11-27",
            vec![up_item("300750.SZ", "宁德时代", 1, 3.2)],
        ),
    );
    let (_state, app) = app_with(provider.clone());

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/limit-pools?kind=down").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "down");
    assert_eq!(body["items"][0]["symbol"], "000002.SZ");

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/limit-pools?kind=broken").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "broken");
    assert_eq!(body["items"][0]["symbol"], "300750.SZ");
    assert_eq!(provider.calls(), ["limit_pools:down", "limit_pools:broken"]);
}

// ------------------------------------------------------------ 2. limit-pools 历史 / 参数

/// 显式 `date` 只读本地历史：无行 404；有行 200 且不打 provider。
#[tokio::test]
async fn explicit_date_reads_local_history_and_404s_when_absent() {
    let provider = Arc::new(FakeProvider::new());
    let (state, app) = app_with(provider.clone());

    let (status, _headers, body) = get(
        &app,
        "/api/v1/market-data/ashare/limit-pools?kind=up&date=2020-01-02",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["detail"]["code"], "pool_history_unavailable");
    assert_eq!(provider.calls(), Vec::<String>::new(), "历史日期不得打上游");

    // 预置本地历史（上游不提供历史；只能来自写穿 / 回填）。
    let row = |symbol: &str, boards: i32| roostbot_store::LimitPoolRow {
        pool_date: date("2020-01-02"),
        kind: "up".to_owned(),
        symbol: symbol.to_owned(),
        name: "历史股".to_owned(),
        market: Some(0),
        price: Some(10.0),
        change_pct: Some(10.0),
        amount: Some(1_000.0),
        turnover_rate: Some(1.0),
        float_market_cap: Some(1_000_000.0),
        total_market_cap: Some(2_000_000.0),
        boards: Some(boards),
        first_seal_time: Some("09:30:00".to_owned()),
        last_seal_time: Some("09:30:00".to_owned()),
        seal_amount: Some(500.0),
        broken_times: Some(0),
        limit_price: None,
        amplitude: None,
        pe_ratio: None,
        industry: Some("银行".to_owned()),
        limit_stat: Some(json!({ "days": boards, "times": boards })),
        captured_at: chrono::Utc::now(),
    };
    state
        .stores
        .market
        .replace_limit_pool_rows(&[row("600000.SH", 1), row("600036.SH", 3)])
        .await
        .expect("预置历史");

    let (status, headers, body) = get(
        &app,
        "/api/v1/market-data/ashare/limit-pools?kind=up&date=2020-01-02",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["source"], "history");
    assert_eq!(body["stale"], false);
    assert_eq!(body["kind"], "up");
    assert_eq!(body["date"], "2020-01-02");
    assert_eq!(body["requested_date"], "2020-01-02");
    assert_eq!(body["count"], 2);
    assert_eq!(
        body["as_of"], "2020-01-02T15:00:00+08:00",
        "历史行的 as_of 是数据日收盘"
    );
    assert_eq!(body["items"][0]["symbol"], "600036.SH", "boards 降序");
    assert_eq!(body["items"][0]["boards"], 3);
    assert_eq!(body["items"][0]["limit_stat"]["times"], 3);
    assert_eq!(warning(&headers), None);
    assert_eq!(provider.calls(), Vec::<String>::new(), "历史日期不得打上游");
}

/// kind / date 非法 → 400 `bad_request`；未来日期也 400。
#[tokio::test]
async fn invalid_kind_and_date_are_400() {
    let provider = Arc::new(FakeProvider::new());
    let (_state, app) = app_with(provider);

    for uri in [
        "/api/v1/market-data/ashare/limit-pools?kind=main",
        "/api/v1/market-data/ashare/limit-pools?kind=previous",
        "/api/v1/market-data/ashare/limit-pools?date=2026-13-01",
        "/api/v1/market-data/ashare/limit-pools?date=not-a-date",
    ] {
        let (status, _, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["detail"]["code"], "bad_request", "{uri}: {body}");
    }

    let future = (chrono::Utc::now() + chrono::TimeDelta::days(3))
        .format("%Y-%m-%d")
        .to_string();
    let uri = format!("/api/v1/market-data/ashare/limit-pools?date={future}");
    let (status, _, body) = get(&app, &uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
    assert_eq!(body["detail"]["code"], "bad_request");
}

// ------------------------------------------------------------ 3. unusual

/// `type` 逗号分隔 → 传给 provider 的 kinds；响应原样透传。
#[tokio::test]
async fn unusual_filters_types_and_passes_the_limit() {
    let provider = Arc::new(FakeProvider::new());
    provider.set_unusual(unusual_body(
        &["big_buy", "seal_up"],
        vec![
            unusual_item("002548.SZ", "big_buy", 8193),
            unusual_item("600519.SH", "seal_up", 4),
        ],
    ));
    let (_state, app) = app_with(provider.clone());

    let (status, headers, body) = get(
        &app,
        "/api/v1/market-data/ashare/unusual?type=big_buy,seal_up&limit=200",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["types"], json!(["big_buy", "seal_up"]));
    assert_eq!(body["count"], 2);
    assert_eq!(body["items"][0]["type"], "big_buy");
    assert_eq!(body["items"][0]["type_code"], 8193);
    assert_eq!(
        body["items"][0]["info"], "988400,4.87000,-0.086304,4813508.00",
        "info 原样透传，不猜语义"
    );
    assert_eq!(warning(&headers), None);
    assert_eq!(provider.calls(), ["unusual:big_buy,seal_up:200"]);

    // 缺省 limit = 50、缺省 type = 全部（空 kinds）。
    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/unusual?type=big_buy").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        provider.calls().last().map(String::as_str),
        Some("unusual:big_buy:50")
    );
}

/// 未知 type / 非法 limit → 400；limit=200 是上限（201 拒绝）。
#[tokio::test]
async fn invalid_unusual_params_are_400() {
    let provider = Arc::new(FakeProvider::new());
    let (_state, app) = app_with(provider.clone());

    for uri in [
        "/api/v1/market-data/ashare/unusual?type=not_a_thing",
        "/api/v1/market-data/ashare/unusual?type=,",
        "/api/v1/market-data/ashare/unusual?limit=0",
        "/api/v1/market-data/ashare/unusual?limit=201",
        "/api/v1/market-data/ashare/unusual?limit=abc",
    ] {
        let (status, _, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["detail"]["code"], "bad_request", "{uri}: {body}");
    }
    assert_eq!(
        provider.calls(),
        Vec::<String>::new(),
        "参数非法不得打 provider"
    );
}

// ------------------------------------------------------------ 4. sentiment

/// 口径自洽：seal_rate = up/(up+broken)，promotion/premium/losing 与假数据一致，
/// trend 按日期升序且包含实时算出的当日行。
#[tokio::test]
async fn sentiment_metrics_follow_the_adr_formula() {
    let provider = Arc::new(FakeProvider::new());
    // up：10 家（7 个首板 + 1 个 2 板 + 2 个 3 板）；broken：5；down：2 → 触板 15。
    let mut up_items = Vec::new();
    for index in 0..7 {
        up_items.push(up_item(&format!("00000{index}.SZ"), "首板", 1, 10.0));
    }
    up_items.push(up_item("600001.SH", "二板", 2, 20.0));
    up_items.push(up_item("600002.SH", "三板A", 3, 30.0));
    up_items.push(up_item("600003.SH", "三板B", 3, 30.0));
    provider.set_limit_pools(LimitPoolKind::Up, pool_body("up", "2026-11-27", up_items));
    provider.set_limit_pools(
        LimitPoolKind::Down,
        pool_body(
            "down",
            "2026-11-27",
            vec![
                pool_item("000004.SZ", "跌停A", -10.0),
                pool_item("000005.SZ", "跌停B", -10.0),
            ],
        ),
    );
    provider.set_limit_pools(
        LimitPoolKind::Broken,
        pool_body(
            "broken",
            "2026-11-27",
            (0..5)
                .map(|index| up_item(&format!("30000{index}.SZ"), "炸板", 1, 6.0))
                .collect(),
        ),
    );
    // 昨日涨停池 4 家：今日 zdp = +5 / -2 / +1 / -3 → 均值 +0.25%，
    // 下跌 2/4 = 0.5。
    provider.set_previous(pool_body(
        "previous",
        "2026-11-27",
        vec![
            pool_item("601001.SH", "昨涨停A", 5.0),
            pool_item("601002.SH", "昨涨停B", -2.0),
            pool_item("601003.SH", "昨涨停C", 1.0),
            pool_item("601004.SH", "昨涨停D", -3.0),
        ],
    ));

    let (state, app) = app_with(provider);
    // 预置一个更早的交易日的情绪行：trend 必须按日期升序包含它。
    state
        .stores
        .market
        .upsert_sentiment_row(&sentiment_row("2026-11-26", 300, 1, 20))
        .await
        .expect("预置历史情绪");

    let (status, headers, body) = get(&app, "/api/v1/market-data/ashare/sentiment").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["date"], "2026-11-27");
    assert_eq!(body["limit_up_count"], 10);
    assert_eq!(body["limit_down_count"], 2);
    assert_eq!(body["broken_count"], 5);
    assert_eq!(body["touched_count"], 15);
    assert_eq!(body["max_boards"], 3);
    assert_eq!(
        body["board_distribution"],
        json!([{"boards": 1, "count": 7}, {"boards": 2, "count": 1}, {"boards": 3, "count": 2}])
    );
    assert_close(&body["seal_rate"], round4(10.0 / 15.0));
    assert_close(&body["promotion_rate"], round4(3.0 / 4.0));
    assert_close(&body["yesterday_limit_up_premium"], 0.0025);
    assert_close(&body["losing_effect"], 0.5);
    assert_eq!(body["yesterday_limit_up_count"], 4);
    assert_eq!(body["stale"], false);
    assert_eq!(warning(&headers), None);

    // trend 升序：老的在前，当日行在最后且与顶层指标一致。
    let trend = body["trend"].as_array().expect("trend 是数组");
    assert_eq!(trend.len(), 2, "预置 1 天 + 实时 1 天：{trend:?}");
    assert_eq!(trend[0]["date"], "2026-11-26");
    assert_eq!(trend[0]["limit_up_count"], 300);
    assert_eq!(trend[1]["date"], "2026-11-27");
    assert_eq!(trend[1]["limit_up_count"], 10);
    assert_close(&trend[1]["seal_rate"], round4(10.0 / 15.0));
    assert!(
        trend[1].get("board_distribution").is_none(),
        "trend 行只带趋势字段（board_distribution 只在顶层）：{:?}",
        trend[1]
    );

    // 当日情绪行已 upsert。
    let history = state
        .stores
        .market
        .sentiment_row_history(20)
        .await
        .expect("读情绪历史");
    assert_eq!(history.len(), 2);
    assert_eq!(
        history.last().map(|row| row.pool_date),
        Some(date("2026-11-27"))
    );
    assert_eq!(history.last().map(|row| row.touched_count), Some(15));
}

/// 无昨日池（空池）：三个派生指标 + 昨日家数全部 null，不补 0。
#[tokio::test]
async fn sentiment_without_yesterday_pool_is_null_not_zero() {
    let provider = Arc::new(FakeProvider::new());
    provider.set_limit_pools(
        LimitPoolKind::Up,
        pool_body(
            "up",
            "2026-11-27",
            vec![up_item("000158.SZ", "常山北明", 1, 10.0)],
        ),
    );
    provider.set_limit_pools(
        LimitPoolKind::Down,
        pool_body("down", "2026-11-27", Vec::new()),
    );
    provider.set_limit_pools(
        LimitPoolKind::Broken,
        pool_body("broken", "2026-11-27", Vec::new()),
    );
    provider.set_previous(pool_body("previous", "2026-11-27", Vec::new()));
    let (_state, app) = app_with(provider);

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/sentiment").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["promotion_rate"], Value::Null);
    assert_eq!(body["yesterday_limit_up_premium"], Value::Null);
    assert_eq!(body["losing_effect"], Value::Null);
    assert_eq!(body["yesterday_limit_up_count"], Value::Null);
    // 当日池子自洽：1 封 / 1 触板 = 1.0，空池 max_boards = 0。
    assert_close(&body["seal_rate"], 1.0);
    assert_eq!(body["touched_count"], 1);
    assert_eq!(body["max_boards"], 1);
}

/// 空池（没有涨停也没有炸板）：seal_rate → null、max_boards 0、distribution 空。
#[tokio::test]
async fn sentiment_with_empty_pools_has_null_seal_rate() {
    let provider = Arc::new(FakeProvider::new());
    for (kind, name) in [
        (LimitPoolKind::Up, "up"),
        (LimitPoolKind::Down, "down"),
        (LimitPoolKind::Broken, "broken"),
    ] {
        provider.set_limit_pools(kind, pool_body(name, "2026-11-27", Vec::new()));
    }
    provider.set_previous(pool_body("previous", "2026-11-27", Vec::new()));
    let (_state, app) = app_with(provider);

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/sentiment").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["seal_rate"], Value::Null);
    assert_eq!(body["max_boards"], 0);
    assert_eq!(body["board_distribution"], json!([]));
    assert_eq!(body["trend"].as_array().map(Vec::len), Some(1));
}

/// stale：任一池子降级 → 整组标 stale，补 `Warning: 110`，落库行也是 stale。
#[tokio::test]
async fn stale_sentiment_is_200_with_warning_header() {
    let provider = Arc::new(FakeProvider::new());
    let mut stale_up = pool_body(
        "up",
        "2026-11-27",
        vec![up_item("000158.SZ", "常山北明", 1, 10.0)],
    );
    stale_up["stale"] = json!(true);
    stale_up["source"] = json!("stale_cache");
    stale_up["as_of"] = json!("2026-11-27T09:30:00+08:00");
    provider.set_limit_pools(LimitPoolKind::Up, stale_up);
    provider.set_limit_pools(
        LimitPoolKind::Down,
        pool_body("down", "2026-11-27", Vec::new()),
    );
    provider.set_limit_pools(
        LimitPoolKind::Broken,
        pool_body("broken", "2026-11-27", Vec::new()),
    );
    provider.set_previous(pool_body("previous", "2026-11-27", Vec::new()));

    let (state, app) = app_with(provider);
    let (status, headers, body) = get(&app, "/api/v1/market-data/ashare/sentiment").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stale"], true);
    assert_eq!(warning(&headers), Some(STALE_WARNING));
    // 四份 as_of 取最早的（stale 的那份不能装作最新）。
    assert_eq!(body["as_of"], "2026-11-27T09:30:00+08:00");
    let history = state
        .stores
        .market
        .sentiment_row_history(20)
        .await
        .expect("读情绪历史");
    assert_eq!(history.last().map(|row| row.stale), Some(true));
}

// ------------------------------------------------------------ 5. 错误出口

/// provider 默认实现（没有 A 股能力）→ 501 `ashare_unavailable`。
#[tokio::test]
async fn unavailable_provider_is_501_for_all_three_routes() {
    let provider = Arc::new(FakeProvider::new());
    let (_state, app) = app_with(provider);

    for uri in [
        "/api/v1/market-data/ashare/limit-pools",
        "/api/v1/market-data/ashare/unusual",
        "/api/v1/market-data/ashare/sentiment",
    ] {
        let (status, _, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}: {body}");
        assert_eq!(
            body["detail"]["code"], "ashare_unavailable",
            "{uri}: {body}"
        );
    }
}

/// 未配置 / 禁用行情源 → 503 `market_unconfigured`（ADR 2.4），不是 501 / 空数组。
#[tokio::test]
async fn unconfigured_market_is_503() {
    let mut settings = test_settings();
    settings.market_disabled = true;
    let state = AppState::builder(settings, None).build();
    let app = roostbot_api::router(state);

    for uri in [
        "/api/v1/market-data/ashare/limit-pools",
        "/api/v1/market-data/ashare/unusual",
        "/api/v1/market-data/ashare/sentiment",
    ] {
        let (status, _, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
        assert_eq!(
            body["detail"]["code"], "market_unconfigured",
            "{uri}: {body}"
        );
    }
}

/// 上游失败且没有 stale → 502 `upstream_unavailable`（不返回半套数字 / 空数组）。
#[tokio::test]
async fn upstream_failure_without_stale_is_502() {
    let provider = Arc::new(FakeProvider::new());
    let (_state, app) = app_with(provider.clone());

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/limit-pools").await;
    assert_eq!(
        status,
        StatusCode::NOT_IMPLEMENTED,
        "先确认未配置是 501：{body}"
    );

    provider.set_upstream_error(true);
    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/limit-pools").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["detail"]["code"], "upstream_unavailable");

    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/unusual").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["detail"]["code"], "upstream_unavailable");

    // sentiment：任一池子失败都不返回半套数字。
    let (status, _, body) = get(&app, "/api/v1/market-data/ashare/sentiment").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["detail"]["code"], "upstream_unavailable");
}

/// stale 的实时池子：200 + `Warning: 110`，并且 stale 数据照样写穿历史。
#[tokio::test]
async fn stale_live_limit_pools_is_200_with_warning() {
    let provider = Arc::new(FakeProvider::new());
    let mut stale_body = pool_body(
        "up",
        "2026-11-27",
        vec![up_item("000158.SZ", "常山北明", 1, 10.0)],
    );
    stale_body["stale"] = json!(true);
    stale_body["source"] = json!("stale_cache");
    provider.set_limit_pools(LimitPoolKind::Up, stale_body);
    let (state, app) = app_with(provider);

    let (status, headers, body) = get(&app, "/api/v1/market-data/ashare/limit-pools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stale"], true);
    assert_eq!(body["source"], "stale_cache");
    assert_eq!(warning(&headers), Some(STALE_WARNING));
    let rows = state
        .stores
        .market
        .limit_pool_rows("up", date("2026-11-27"))
        .await
        .expect("读内存历史");
    assert_eq!(
        rows.len(),
        1,
        "stale 数据也要写穿历史（带 stale 的是缓存快照）"
    );
}

// ------------------------------------------------------------ 预置情绪行

fn sentiment_row(
    pool_date: &str,
    limit_up_count: i32,
    limit_down_count: i32,
    broken_count: i32,
) -> SentimentRow {
    let touched_count = limit_up_count + broken_count;
    SentimentRow {
        pool_date: date(pool_date),
        limit_up_count,
        limit_down_count,
        broken_count,
        touched_count,
        max_boards: 5,
        board_distribution: json!([{ "boards": 1, "count": limit_up_count }]),
        seal_rate: (touched_count > 0)
            .then(|| f64::from(limit_up_count) / f64::from(touched_count)),
        promotion_rate: Some(0.1),
        yesterday_limit_up_premium: Some(0.01),
        losing_effect: Some(0.2),
        yesterday_limit_up_count: Some(10),
        as_of: as_of("2026-11-26T15:00:00+08:00"),
        stale: false,
        source: "eastmoney".to_owned(),
        computed_at: chrono::Utc::now(),
    }
}

//! 面板接口（overview / analyst-data / earnings-calendar）的**离线**集成测试。
//!
//! 上游响应全部是 `tests/fixtures/` 里录制的真实东财响应（2026-11-28 录制），
//! 注入的 `FakeTransport` 按 URL 片段回放，一次网络都不打。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use roostbot_market::{
    EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport, InstrumentKind, MarketError,
    MarketProvider,
};
use serde_json::Value;

// ---------------------------------------------------------------- 假传输

#[derive(Debug, Clone)]
struct FakeResponse {
    status: u16,
    body: String,
}

impl FakeResponse {
    fn ok(fixture: &str) -> Self {
        Self {
            status: 200,
            body: fixture.to_owned(),
        }
    }

    fn raw(body: &str) -> Self {
        Self {
            status: 200,
            body: body.to_owned(),
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            body: "{}".to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct FakeTransport {
    routes: Vec<(String, FakeResponse)>,
    urls: Arc<Mutex<Vec<String>>>,
    counts: Arc<Mutex<HashMap<String, usize>>>,
}

impl FakeTransport {
    fn new(routes: Vec<(String, FakeResponse)>) -> Self {
        Self {
            routes,
            urls: Arc::new(Mutex::new(Vec::new())),
            counts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().expect("urls 锁").clone()
    }

    fn count(&self, needle: &str) -> usize {
        self.counts
            .lock()
            .expect("counts 锁")
            .get(needle)
            .copied()
            .unwrap_or(0)
    }
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
        self.urls.lock().expect("urls 锁").push(url.to_owned());
        for (needle, response) in &self.routes {
            if url.contains(needle) {
                *self
                    .counts
                    .lock()
                    .expect("counts 锁")
                    .entry(needle.clone())
                    .or_insert(0) += 1;
                return Ok(HttpResponse {
                    status: response.status,
                    body: response.body.clone().into_bytes(),
                    retry_after_secs: None,
                });
            }
        }
        // 没录制到的 URL 一律 404：出现它就是用例写漏了。
        Ok(HttpResponse {
            status: 404,
            body: b"{}".to_vec(),
            retry_after_secs: None,
        })
    }
}

// ---------------------------------------------------------------- 夹具

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("读 fixture {path} 失败：{err}"))
}

fn provider(routes: Vec<(String, FakeResponse)>) -> (EastmoneyProvider, FakeTransport) {
    let transport = FakeTransport::new(routes);
    let provider =
        EastmoneyProvider::with_transport(Arc::new(transport.clone()), EastmoneyConfig::default());
    (provider, transport)
}

/// GOOGL 概览的 5 个上游：报价 + 资料 + 证券资料 + 财务指标 + 现金流 + 日线。
fn googl_overview_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![
        (
            "qt/stock/get?secid=105.GOOGL".to_owned(),
            FakeResponse::ok(&fixture("overview_quote_googl.json")),
        ),
        (
            "reportName=RPT_USF10_INFO_ORGPROFILE".to_owned(),
            FakeResponse::ok(&fixture("overview_profile_googl.json")),
        ),
        (
            "reportName=RPT_USF10_INFO_SECURITYINFO".to_owned(),
            FakeResponse::ok(&fixture("overview_security_googl.json")),
        ),
        (
            "reportName=RPT_USF10_FN_GMAININDICATOR".to_owned(),
            FakeResponse::ok(&fixture("overview_indicators_googl.json")),
        ),
        (
            "reportName=RPT_USSK_FN_CASHFLOW".to_owned(),
            FakeResponse::ok(&fixture("overview_cashflow_googl.json")),
        ),
        (
            "kline/get?secid=105.GOOGL".to_owned(),
            FakeResponse::ok(&fixture("overview_kline_googl.json")),
        ),
    ])
}

fn googl_analyst_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![(
        "reportName=RPT_USF10_INFO_ORGRATING".to_owned(),
        FakeResponse::ok(&fixture("analyst_googl.json")),
    )])
}

fn assert_envelope(envelope: &Value) {
    assert_eq!(envelope["stale"], false, "{envelope}");
    assert_eq!(envelope["source"], "eastmoney", "{envelope}");
    let as_of = envelope["as_of"].as_str().expect("as_of 是字符串");
    DateTime::parse_from_rfc3339(as_of)
        .unwrap_or_else(|err| panic!("as_of 不是 RFC 3339：{as_of} {err}"));
}

fn approx(value: &Value, expected: f64) {
    let actual = value
        .as_f64()
        .unwrap_or_else(|| panic!("不是数字：{value}"));
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}

// ---------------------------------------------------------------- 概览：成功

#[tokio::test]
async fn overview_returns_the_company_overview_shape() {
    let (provider, transport) = googl_overview_provider();
    let envelope = provider
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("概览成功");
    assert_envelope(&envelope);
    assert_eq!(envelope["type"], "company_overview");
    assert_eq!(envelope["symbol"], "GOOGL");
    assert_eq!(envelope["name"], "谷歌-A");
    assert_eq!(envelope["nameLocal"], "谷歌-A");
    assert_eq!(envelope["nameEn"], "Alphabet Inc.");
    assert_eq!(envelope["currency"], "USD");
    assert_eq!(envelope["reportedCurrency"], "USD");
    assert_eq!(envelope["assetClass"], "equity");
    // 信封时间带交易所时区偏移，不是裸 UTC。
    let as_of = envelope["as_of"].as_str().expect("as_of");
    assert!(
        as_of.contains("-05:00") || as_of.contains("-04:00"),
        "{as_of}"
    );

    let quote = &envelope["quote"];
    approx(&quote["price"], 274.96);
    approx(&quote["change"], 1.86);
    approx(&quote["changePct"], 0.68);
    approx(&quote["previousClose"], 273.1);
    approx(&quote["open"], 279.135);
    approx(&quote["dayHigh"], 279.58);
    approx(&quote["dayLow"], 270.03);
    // 52 周区间来自 f174 / f175，与价格同一套 decimal 换算。
    approx(&quote["yearHigh"], 408.17);
    approx(&quote["yearLow"], 262.73);
    approx(&quote["pe"], 25.58);
    assert_eq!(quote["volume"], 22_623_041_i64);
    let market_cap = quote["marketCap"].as_f64().expect("市值是数字");
    assert!(
        (market_cap - 3_380_358_240_000.0).abs() < 1.0,
        "{market_cap}"
    );
    assert!(
        quote["as_of_local"]
            .as_str()
            .unwrap_or("")
            .contains("-05:00")
            || quote["as_of_local"]
                .as_str()
                .unwrap_or("")
                .contains("-04:00"),
        "{}",
        quote["as_of_local"]
    );

    // 公司资料 + 证券资料。
    let profile = &envelope["profile"];
    assert_eq!(profile["industry"], "互动媒体与服务");
    assert_eq!(profile["exchange"], "NASDAQ");
    assert_eq!(profile["isin"], "US02079K3059");
    assert_eq!(profile["listingDate"], "2004-08-19");
    assert_eq!(profile["employees"], 190_820_i64);

    // 季度财务：由旧到新、只含单季报。
    let quarters = envelope["quarterlyFundamentals"]
        .as_array()
        .expect("季度财务");
    assert!(!quarters.is_empty());
    let latest = quarters.last().expect("最后一期");
    assert_eq!(latest["period"], "2026/Q3");
    approx(&latest["revenue"], 127_577_000_000.0);
    approx(&latest["netIncome"], 26_468_000_000.0);
    approx(&latest["epsDiluted"], 2.12);
    let gross = latest["grossMargin"].as_f64().expect("毛利率是数字");
    assert!((gross - 0.5969).abs() < 1e-4, "{gross}");
    assert!(latest["operatingIncome"].is_null(), "指标表没有营业利润");

    // 现金流：经营 / 资本开支 / 自由现金流。
    let cash = envelope["cashFlow"].as_array().expect("现金流");
    assert!(!cash.is_empty());
    let latest_cash = cash.last().expect("最近一季现金流");
    approx(&latest_cash["operatingCashFlow"], 42_290_000_000.0);
    approx(&latest_cash["capitalExpenditure"], -51_355_000_000.0);
    approx(&latest_cash["freeCashFlow"], -9_065_000_000.0);

    // 价格表现：日线 260 根，长周期都在。
    let performance = &envelope["performance"];
    for key in ["1D", "5D", "1M", "3M", "6M", "YTD", "1Y"] {
        assert!(performance[key].is_number(), "{key} 缺失：{performance}");
    }

    // 所有块确实来自各自的上游接口。
    let urls = transport.urls();
    for needle in [
        "reportName=RPT_USF10_INFO_ORGPROFILE",
        "reportName=RPT_USF10_INFO_SECURITYINFO",
        "reportName=RPT_USF10_FN_GMAININDICATOR",
        "reportName=RPT_USSK_FN_CASHFLOW",
        "kline/get?secid=105.GOOGL",
    ] {
        assert!(
            urls.iter().any(|url| url.contains(needle)),
            "没请求 {needle}"
        );
    }
}

/// A 股没有美股 F10：只回报价，资料 / 财务 / 表现整块省略（不是空对象、不是 0）。
#[tokio::test]
async fn overview_omits_blocks_the_source_does_not_cover() {
    let (provider, transport) = provider(vec![(
        "qt/stock/get?secid=1.600519".to_owned(),
        FakeResponse::ok(&fixture("snapshot_600519.json")),
    )]);
    let envelope = provider
        .overview(InstrumentKind::Stock, "600519.SH")
        .await
        .expect("A 股概览");
    assert_envelope(&envelope);
    assert_eq!(envelope["symbol"], "600519.SH");
    assert_eq!(envelope["currency"], "CNY");
    for omitted in [
        "nameEn",
        "reportedCurrency",
        "profile",
        "performance",
        "quarterlyFundamentals",
        "cashFlow",
        "earningsSurprises",
    ] {
        assert!(
            envelope.get(omitted).is_none(),
            "{omitted} 在 A 股上必须省略：{envelope}"
        );
    }
    assert!(envelope["quote"]["price"].is_number());
    assert!(
        transport
            .urls()
            .iter()
            .all(|url| url.contains("qt/stock/get")),
        "非美股不该打 datacenter：{:?}",
        transport.urls()
    );
}

/// 资料 / 财务块的上游坏掉：整份概览仍可用（报价 + 其它块），不 panic。
#[tokio::test]
async fn overview_survives_a_broken_auxiliary_endpoint() {
    let (provider, _) = provider(vec![
        (
            "qt/stock/get?secid=105.GOOGL".to_owned(),
            FakeResponse::ok(&fixture("overview_quote_googl.json")),
        ),
        (
            "reportName=RPT_USF10_INFO_ORGPROFILE".to_owned(),
            FakeResponse::raw("<html>503</html>"),
        ),
        (
            "reportName=RPT_USF10_INFO_SECURITYINFO".to_owned(),
            FakeResponse::status(500),
        ),
        (
            "reportName=RPT_USF10_FN_GMAININDICATOR".to_owned(),
            FakeResponse::raw("<html>not json</html>"),
        ),
        (
            "reportName=RPT_USSK_FN_CASHFLOW".to_owned(),
            FakeResponse::status(429),
        ),
        (
            "kline/get?secid=105.GOOGL".to_owned(),
            FakeResponse::status(502),
        ),
    ]);
    let envelope = provider
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("报价可用时概览不该整体失败");
    assert_eq!(envelope["symbol"], "GOOGL");
    assert!(envelope["quote"]["price"].is_number());
    for omitted in [
        "profile",
        "performance",
        "quarterlyFundamentals",
        "cashFlow",
    ] {
        assert!(envelope.get(omitted).is_none(), "{omitted} 应被省略");
    }
}

/// 报价本身不存在（`rc != 0`）→ 404 语义，不是空概览。
#[tokio::test]
async fn overview_of_an_unknown_symbol_is_not_found() {
    let (provider, _) = provider(vec![(
        "qt/stock/get?secid=105.GOOGL".to_owned(),
        FakeResponse::raw(r#"{"rc":102,"data":null}"#),
    )]);
    let error = provider
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect_err("未知标的不能返回数据");
    assert!(matches!(error, MarketError::NotFound { .. }), "{error:?}");
}

/// 报价 429 / 500 的错误分类沿用既有语义（API 层翻 429 / 502）。
#[tokio::test]
async fn overview_keeps_the_existing_error_classification() {
    let (rate_limited, _) = provider(vec![(
        "qt/stock/get?secid=105.GOOGL".to_owned(),
        FakeResponse::status(429),
    )]);
    let error = rate_limited
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect_err("429");
    assert!(
        matches!(error, MarketError::RateLimited { .. }),
        "{error:?}"
    );

    let (failing, _) = provider(vec![(
        "qt/stock/get?secid=105.GOOGL".to_owned(),
        FakeResponse::status(500),
    )]);
    let error = failing
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect_err("500");
    match error {
        MarketError::Upstream { status, .. } => assert_eq!(status, Some(500)),
        other => panic!("应为 Upstream，实际 {other:?}"),
    }
}

#[tokio::test]
async fn overview_second_call_hits_the_cache_and_not_upstream() {
    let (provider, transport) = googl_overview_provider();
    let first = provider
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("第一次");
    let second = provider
        .overview(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("第二次");
    assert_eq!(first["source"], "eastmoney");
    assert_eq!(second["source"], "cache");
    assert_eq!(first["quote"], second["quote"]);
    assert_eq!(
        transport.count("qt/stock/get?secid=105.GOOGL"),
        1,
        "TTL 内报价只打一次"
    );
    assert_eq!(
        transport.count("reportName=RPT_USF10_FN_GMAININDICATOR"),
        1,
        "TTL 内财务只打一次"
    );
}

// ---------------------------------------------------------------- 分析师

#[tokio::test]
async fn analyst_data_returns_targets_and_rating_changes() {
    let (provider, transport) = googl_analyst_provider();
    let envelope = provider
        .analyst_data(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("分析师数据");
    assert_envelope(&envelope);
    assert_eq!(envelope["symbol"], "GOOGL");
    assert_eq!(envelope["currency"], "USD");
    let grades = envelope["grades"].as_array().expect("grades");
    assert_eq!(grades.len(), 2, "只有真正的评级变化才输出：{envelope}");
    assert_eq!(grades[0]["action"], "downgrade");
    assert_eq!(grades[0]["date"], "2024-05-08");
    assert_eq!(grades[0]["rating"], "持有");
    assert_eq!(grades[0]["previousRating"], "买入");
    assert_eq!(grades[1]["action"], "upgrade");
    assert_eq!(grades[1]["date"], "2024-07-30");
    assert_eq!(envelope["count"], 2);
    // 目标价窗口以"现在"为界，测试只断言形状与上限，具体均值由纯函数单测覆盖。
    let targets = &envelope["priceTargets"];
    if !targets.is_null() {
        assert!(targets["targetHigh"].as_f64().unwrap_or(0.0) >= 0.0);
        assert!(targets["asOf"].is_string());
    }
    assert!(
        transport
            .urls()
            .iter()
            .all(|url| url.contains("reportName=RPT_USF10_INFO_ORGRATING")),
        "分析师数据只该打评级接口"
    );
}

/// 接口正常但该标的没有覆盖：空是**事实**，不是 501。
#[tokio::test]
async fn analyst_data_without_coverage_is_an_empty_answer() {
    let (provider, _) = provider(vec![(
        "reportName=RPT_USF10_INFO_ORGRATING".to_owned(),
        FakeResponse::ok(&fixture("analyst_empty_snap.json")),
    )]);
    let envelope = provider
        .analyst_data(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("没有覆盖也是成功响应");
    assert!(envelope["priceTargets"].is_null());
    assert_eq!(envelope["grades"].as_array().map(Vec::len), Some(0));
    assert_eq!(envelope["count"], 0);
}

/// A 股 / 港股没有美股评级数据集：501 语义（`Unavailable`），不发请求。
#[tokio::test]
async fn analyst_data_is_unavailable_for_non_us_listings() {
    let (provider, transport) = provider(vec![]);
    for symbol in ["600519.SH", "00700.HK"] {
        let error = provider
            .analyst_data(InstrumentKind::Stock, symbol)
            .await
            .expect_err("非美股必须报不可用");
        match error {
            MarketError::Unavailable { code, .. } => {
                assert_eq!(code, "analyst_data_unavailable", "{symbol}");
            }
            other => panic!("应为 Unavailable，实际 {other:?}"),
        }
    }
    assert!(transport.urls().is_empty(), "不可用不该打上游");
}

#[tokio::test]
async fn analyst_data_second_call_hits_the_cache() {
    let (provider, transport) = googl_analyst_provider();
    let first = provider
        .analyst_data(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("第一次");
    let second = provider
        .analyst_data(InstrumentKind::Stock, "GOOGL")
        .await
        .expect("第二次");
    assert_eq!(first["source"], "eastmoney");
    assert_eq!(second["source"], "cache");
    assert_eq!(
        transport.count("reportName=RPT_USF10_INFO_ORGRATING"),
        1,
        "TTL 内只打一次"
    );
}

/// 上游形状变了（`9501 报表配置不存在`）→ Invalid（502），不能静默空数组。
#[tokio::test]
async fn analyst_data_rejects_a_changed_upstream_shape() {
    let (provider, _) = provider(vec![(
        "reportName=RPT_USF10_INFO_ORGRATING".to_owned(),
        FakeResponse::raw(
            r#"{"success":false,"message":"报表配置不存在,RPT_USF10_INFO_ORGRATING","code":9501}"#,
        ),
    )]);
    let error = provider
        .analyst_data(InstrumentKind::Stock, "GOOGL")
        .await
        .expect_err("形状变化必须报错");
    assert!(matches!(error, MarketError::Invalid { .. }), "{error:?}");
}

// ---------------------------------------------------------------- 财报日历

/// 东财没有财报日历：稳定 501 code，不返回空数组。
#[tokio::test]
async fn earnings_calendar_is_unavailable_with_a_stable_code() {
    let (provider, transport) = provider(vec![]);
    let error = provider
        .earnings_calendar(Some("2026-11-28"), Some("2026-12-05"))
        .await
        .expect_err("没有数据源");
    match error {
        MarketError::Unavailable { code, message } => {
            assert_eq!(code, "earnings_calendar_unavailable");
            assert!(!message.is_empty());
        }
        other => panic!("应为 Unavailable，实际 {other:?}"),
    }
    assert!(transport.urls().is_empty(), "不可用不该打上游");
    assert!(
        !MarketError::Unavailable {
            code: "earnings_calendar_unavailable",
            message: String::new()
        }
        .is_retryable()
    );
}

/// 面板 TTL 按契约：overview 60s / analyst 300s / earnings 300s。
#[test]
fn panel_ttls_match_the_contract() {
    let config = EastmoneyConfig::default();
    assert_eq!(config.overview_ttl, Duration::from_secs(60));
    assert_eq!(config.analyst_ttl, Duration::from_secs(300));
    assert_eq!(config.earnings_ttl, Duration::from_secs(300));
    assert!(
        config.datacenter_url.starts_with("https://"),
        "datacenter 必须是 https"
    );
}

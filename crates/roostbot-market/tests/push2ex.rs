//! push2ex 客户端的**离线**集成测试：上游响应全部来自
//! `tests/fixtures/push2ex/` 里 2026-11-29 录制的真实响应（缺日期 / 周末回退 /
//! 空池 / 异动各类型都由录制覆盖；翻页与昨日涨停池另用按上游字段构造的小
//! payload 补足），注入的 `FakeTransport` 按 URL 片段回放，一次网络都不打。
//!
//! 覆盖：字段映射与单位（价格 /1000、HHMMSS、百分比、`zttj`）、周末回退
//! （`date=20261129` → `qdate=20261127`）、`rc=102` / `data:null` 向前回退且
//! 最多 7 天、分页按 `tc` 收齐与 20 页上限、缓存二次命中、上游失败 stale 降级、
//! 熔断打开 / 半开恢复、异动类型过滤与 limit clamp、未知响应分类、
//! `EastmoneyProvider` / `SourceChain` 的委托。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use roostbot_market::{
    BreakerConfig, ChainConfig, ClockFn, DEFAULT_UNUSUAL_LIMIT, EastmoneyConfig, EastmoneyProvider,
    HttpResponse, HttpTransport, LimitPoolKind, MarketError, MarketProvider, Push2exClient,
    Push2exConfig, SourceChain, UnusualKind,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------- 假传输

#[derive(Debug, Clone)]
struct FakeResponse {
    status: u16,
    body: String,
    retry_after_secs: Option<u64>,
}

impl FakeResponse {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            retry_after_secs: None,
        }
    }
}

/// 按 URL 子串回放响应；`force_status` 设置后所有请求都回这个状态
/// （模拟"第一次成功、第二次上游宕机"）。没录制到的 URL 一律 404：测试里出现
/// 它就是用例写漏了。
#[derive(Debug, Clone)]
struct FakeTransport {
    routes: Vec<(String, FakeResponse)>,
    urls: Arc<Mutex<Vec<String>>>,
    forced_status: Arc<Mutex<Option<u16>>>,
}

impl FakeTransport {
    fn new(routes: Vec<(String, FakeResponse)>) -> Self {
        Self {
            routes,
            urls: Arc::new(Mutex::new(Vec::new())),
            forced_status: Arc::new(Mutex::new(None)),
        }
    }

    fn force_status(&self, status: Option<u16>) {
        *self.forced_status.lock().expect("forced_status 锁") = status;
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().expect("urls 锁").clone()
    }

    fn calls(&self) -> usize {
        self.urls.lock().expect("urls 锁").len()
    }
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
        self.urls.lock().expect("urls 锁").push(url.to_owned());
        if let Some(status) = *self.forced_status.lock().expect("forced_status 锁") {
            return Ok(HttpResponse {
                status,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            });
        }
        for (needle, response) in &self.routes {
            if url.contains(needle.as_str()) {
                return Ok(HttpResponse {
                    status: response.status,
                    body: response.body.clone().into_bytes(),
                    retry_after_secs: response.retry_after_secs,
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

// ---------------------------------------------------------------- 夹具 / 构造

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/push2ex/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("读 fixture {path} 失败：{err}"))
}

/// 注入固定时刻（Asia/Shanghai 的本地时间，不带时区后缀）。
fn clock_at(local: &str) -> ClockFn {
    let naive =
        chrono::NaiveDateTime::parse_from_str(local, "%Y-%m-%dT%H:%M:%S").expect("测试时刻格式");
    let time = Shanghai
        .from_local_datetime(&naive)
        .single()
        .expect("上海时区无夏令时歧义")
        .with_timezone(&Utc);
    Arc::new(move || time)
}

fn push2ex_client(
    routes: Vec<(&str, FakeResponse)>,
    config: Push2exConfig,
    clock: ClockFn,
) -> (Push2exClient, FakeTransport) {
    let transport = FakeTransport::new(
        routes
            .into_iter()
            .map(|(needle, response)| (needle.to_owned(), response))
            .collect(),
    );
    let client = Push2exClient::with_clock(Arc::new(transport.clone()), config, clock);
    (client, transport)
}

/// 上周五（2026-11-27）15:00 收盘后的周末时刻：录制 fixture 的抓取时间。
fn weekend_clock() -> ClockFn {
    clock_at("2026-11-29T12:00:00")
}

fn pool_page(rows: Vec<Value>, qdate: i64, tc: usize) -> Value {
    json!({
        "rc": 0,
        "rt": 110,
        "svr": 0,
        "lt": 2,
        "full": 0,
        "data": { "pool": rows, "qdate": qdate, "tc": tc },
    })
}

fn pool_row(code: &str, market: u32, name: &str, price: i64, boards: i64) -> Value {
    json!({
        "c": code,
        "m": market,
        "n": name,
        "p": price,
        "zdp": 10.0,
        "amount": 1_000_000,
        "hs": 1.0,
        "ltsz": 2_000_000_000.0,
        "tshare": 3_000_000_000.0,
        "lbc": boards,
        "fbt": 92_500,
        "lbt": 92_500,
        "fund": 1_000_000,
        "zbc": 0,
        "hybk": "测试",
        "zttj": { "days": 1, "ct": 1 },
    })
}

fn unusual_row(code: &str, market: u32, name: &str, type_code: u32, time: i64) -> Value {
    json!({
        "c": code,
        "m": market,
        "n": name,
        "t": type_code,
        "tm": time,
        "i": "1,2,3",
    })
}

fn yesterday_row(code: &str, name: &str) -> Value {
    json!({
        "c": code,
        "m": 0,
        "n": name,
        "p": 15_270,
        "ztp": 16_800,
        "zdp": 3.5,
        "amount": 1_000_000,
        "ltsz": 24_289_128_459.15,
        "tshare": 24_410_877_314.4,
        "hs": 1.5,
        "zf": 6.0,
        "zs": 1.2,
        "yfbt": 93_000,
        "ylbc": 2,
        "hybk": "IT服务Ⅱ",
        "zttj": { "days": 2, "ct": 2 },
    })
}

// ---------------------------------------------------------------- 池子

#[tokio::test]
async fn weekend_request_falls_back_to_the_last_trading_day_via_qdate() {
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client.limit_pool(LimitPoolKind::Up).await.expect("涨停池");
    assert_eq!(body["kind"], "up");
    assert_eq!(body["stale"], false);
    assert_eq!(body["source"], "eastmoney");
    // 2026-11-29 是周日：上游回退到 qdate=20261127（周五）。
    assert_eq!(body["date"], "2026-11-27");
    assert_eq!(body["requested_date"], "2026-11-29");
    assert_eq!(body["as_of"], "2026-11-27T15:00:00.000+08:00");
    assert_eq!(body["count"], 3);
    assert_eq!(body["items"].as_array().map(Vec::len), Some(3));

    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("/getTopicZTPool?"), "走涨停池端点：{url}");
    assert!(url.contains("date=20261129"), "date=今天必带：{url}");
    assert!(url.contains("Pageindex=0"), "翻页从 0 起：{url}");
    assert!(url.contains("pagesize=1000"), "页大小 1000：{url}");
    assert!(url.contains("sort=fbt:asc"), "涨停池排序：{url}");
    assert!(url.contains("dpt=wz.ztzt"), "池子 dpt：{url}");
    assert!(
        url.contains("ut=7eea3edcaed734bea9cbfc24409ed989"),
        "公开 ut：{url}"
    );
}

#[tokio::test]
async fn limit_up_pool_maps_fields_and_rounds_units() {
    let (client, _transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_page0.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client.limit_pool(LimitPoolKind::Up).await.expect("涨停池");
    let item = &body["items"][0];
    assert_eq!(item["symbol"], "000158.SZ");
    assert_eq!(item["name"], "常山北明");
    assert_eq!(item["market"], 0);
    // p=15270 → 15.27；zdp=10.014410018920898 → 10.0144%；hs → 1.513。
    assert_eq!(item["price"], 15.27);
    assert_eq!(item["change_pct"], 10.0144);
    assert_eq!(item["amount"], 367_498_032.0);
    assert_eq!(item["turnover_rate"], 1.513);
    assert_eq!(item["float_market_cap"], 24_289_128_459.15);
    assert_eq!(item["total_market_cap"], 24_410_877_314.4);
    assert_eq!(item["boards"], 2);
    // fbt/lbt=92500 → 09:25:00。
    assert_eq!(item["first_seal_time"], "09:25:00");
    assert_eq!(item["last_seal_time"], "09:25:00");
    assert_eq!(item["seal_amount"], 424_882_115.0);
    assert_eq!(item["broken_times"], 0);
    // 涨停池没有涨停价 / 振幅 / PE：null，不补 0。
    assert!(item["limit_price"].is_null(), "{}", item["limit_price"]);
    assert!(item["amplitude"].is_null(), "{}", item["amplitude"]);
    assert!(item["pe_ratio"].is_null(), "{}", item["pe_ratio"]);
    assert_eq!(item["industry"], "IT服务Ⅱ");
    // zttj={days:2,ct:2} → limit_stat={days:2,times:2}。
    assert_eq!(item["limit_stat"], json!({ "days": 2, "times": 2 }));

    let second = &body["items"][1];
    assert_eq!(second["symbol"], "002197.SZ");
    assert_eq!(second["boards"], 3);
    assert_eq!(second["limit_stat"], json!({ "days": 8, "times": 4 }));
}

#[tokio::test]
async fn broken_pool_maps_limit_price_amplitude_and_first_seal_time() {
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZBPool",
            FakeResponse::ok(fixture("zb_pool_page0.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .limit_pool(LimitPoolKind::Broken)
        .await
        .expect("炸板池");
    assert_eq!(body["kind"], "broken");
    assert_eq!(body["count"], 3);
    let item = &body["items"][0];
    assert_eq!(item["symbol"], "600229.SH");
    assert_eq!(item["price"], 6.04);
    // ztp=6550 → 涨停价 6.55；zf → 振幅 15.798；fbt=93002 → 09:30:02。
    assert_eq!(item["limit_price"], 6.55);
    assert_eq!(item["amplitude"], 15.798);
    assert_eq!(item["first_seal_time"], "09:30:02");
    // 炸板池上游没有 lbt / lbc / fund：对应字段 null。
    assert!(item["last_seal_time"].is_null());
    assert!(item["boards"].is_null());
    assert!(item["seal_amount"].is_null());
    assert_eq!(item["broken_times"], 1);
    assert_eq!(item["industry"], "出版");
    assert_eq!(item["limit_stat"], json!({ "days": 3, "times": 2 }));

    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("/getTopicZBPool?"), "{url}");
    assert!(url.contains("sort=fbt:asc"), "{url}");
}

#[tokio::test]
async fn an_empty_pool_is_an_empty_snapshot_not_an_error() {
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicDTPool",
            FakeResponse::ok(fixture("dt_pool_empty.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .limit_pool(LimitPoolKind::Down)
        .await
        .expect("跌停池空池不是错误");
    assert_eq!(body["kind"], "down");
    assert_eq!(body["count"], 0);
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["date"], "2026-11-27");

    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("/getTopicDTPool?"), "{url}");
    assert!(url.contains("sort=fund:asc"), "跌停池按封单额排序：{url}");
}

#[tokio::test]
async fn pools_page_until_tc_is_covered() {
    let payload_page0 = pool_page(
        vec![
            pool_row("000001", 0, "平安银行", 10_000, 1),
            pool_row("600519", 1, "贵州茅台", 1_500_000, 2),
        ],
        20_261_127,
        3,
    );
    let payload_page1 = pool_page(
        vec![pool_row("920001", 0, "北交所股", 20_000, 1)],
        20_261_127,
        3,
    );
    let config = Push2exConfig {
        page_size: 2,
        ..Push2exConfig::default()
    };
    let (client, transport) = push2ex_client(
        vec![
            ("Pageindex=0", FakeResponse::ok(payload_page0.to_string())),
            ("Pageindex=1", FakeResponse::ok(payload_page1.to_string())),
        ],
        config,
        weekend_clock(),
    );

    let body = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("翻页池子");
    // tc=3 / pagesize=2 → 两页收齐；第三行是北交所（920xxx → .BJ）。
    assert_eq!(body["count"], 3);
    assert_eq!(body["items"][2]["symbol"], "920001.BJ");
    assert_eq!(transport.calls(), 2);
    let urls = transport.urls();
    let first_page = &urls[0];
    let second_page = &urls[1];
    assert!(first_page.contains("Pageindex=0"), "{first_page}");
    assert!(first_page.contains("pagesize=2"), "{first_page}");
    assert!(second_page.contains("Pageindex=1"), "{second_page}");
}

#[tokio::test]
async fn pools_stop_at_the_page_cap() {
    let payload = pool_page(
        vec![pool_row("000001", 0, "平安银行", 10_000, 1)],
        20_261_127,
        100,
    );
    let config = Push2exConfig {
        page_size: 1,
        ..Push2exConfig::default()
    };
    let (client, transport) = push2ex_client(
        vec![("getTopicZTPool", FakeResponse::ok(payload.to_string()))],
        config,
        weekend_clock(),
    );

    let body = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("分页封顶");
    // tc=100 / pagesize=1 本应 100 页，但防御上限是 20 页。
    assert_eq!(transport.calls(), 20);
    assert_eq!(body["count"], 20);
    let urls = transport.urls();
    assert!(urls.last().is_some_and(|url| url.contains("Pageindex=19")));
}

#[tokio::test]
async fn as_of_keeps_the_data_day_close_unless_the_data_day_is_today_before_close() {
    // 数据日 = 今天（周五）且未到 15:00 → 用抓取时刻。
    let payload = pool_page(
        vec![pool_row("000001", 0, "平安银行", 10_000, 1)],
        20_261_127,
        1,
    );
    let (client, _transport) = push2ex_client(
        vec![("getTopicZTPool", FakeResponse::ok(payload.to_string()))],
        Push2exConfig::default(),
        clock_at("2026-11-27T10:00:00"),
    );
    let body = client.limit_pool(LimitPoolKind::Up).await.expect("池子");
    assert_eq!(body["requested_date"], "2026-11-27");
    assert_eq!(body["as_of"], "2026-11-27T10:00:00.000+08:00");
}

#[tokio::test]
async fn rc_102_falls_back_to_the_previous_natural_day() {
    let (client, transport) = push2ex_client(
        vec![
            (
                "date=20261129",
                FakeResponse::ok(fixture("zt_pool_no_date.json")),
            ),
            (
                "date=20261128",
                FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
            ),
        ],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("回退成功");
    assert_eq!(body["requested_date"], "2026-11-29");
    assert_eq!(body["date"], "2026-11-27");
    assert_eq!(body["count"], 3);

    let urls = transport.urls();
    assert_eq!(urls.len(), 2, "rc=102 应向前回退一天");
    let today_url = &urls[0];
    let previous_url = &urls[1];
    assert!(today_url.contains("date=20261129"), "{today_url}");
    assert!(previous_url.contains("date=20261128"), "{previous_url}");
}

#[tokio::test]
async fn exhausting_the_fallback_window_is_an_upstream_error() {
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_no_date.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let error = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect_err("回退 7 天仍无数据要报错");
    assert!(matches!(error, MarketError::Upstream { .. }), "{error}");
    // 今天 + 向前 7 个自然日 = 8 次尝试。
    assert_eq!(transport.calls(), 8);
}

// ---------------------------------------------------------------- 缓存 / 熔断

#[tokio::test]
async fn a_second_read_hits_the_cache_without_calling_upstream() {
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let fresh = client.limit_pool(LimitPoolKind::Up).await.expect("首次");
    assert_eq!(fresh["source"], "eastmoney");
    let cached = client.limit_pool(LimitPoolKind::Up).await.expect("缓存");
    assert_eq!(cached["source"], "cache");
    assert_eq!(cached["stale"], false, "cache 命中不是 stale");
    assert_eq!(cached["as_of"], fresh["as_of"], "as_of 保留首次计算的值");
    assert_eq!(cached["count"], 3);
    assert_eq!(transport.calls(), 1, "第二次不能再打上游");
}

#[tokio::test]
async fn a_failed_upstream_serves_the_expired_snapshot_as_stale() {
    let config = Push2exConfig {
        trading_ttl: Duration::ZERO,
        off_hours_ttl: Duration::ZERO,
        ..Push2exConfig::default()
    };
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
        )],
        config,
        weekend_clock(),
    );

    let fresh = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("首次成功");
    assert_eq!(fresh["stale"], false);
    transport.force_status(Some(503));
    let stale = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("降级 stale");
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["source"], "stale_cache");
    assert_eq!(stale["as_of"], fresh["as_of"], "不能伪造 as_of");
    assert_eq!(stale["date"], "2026-11-27");
    assert_eq!(stale["items"][0]["symbol"], "000158.SZ");
}

#[tokio::test]
async fn the_breaker_opens_after_three_failures_and_skips_upstream() {
    let (client, transport) = push2ex_client(vec![], Push2exConfig::default(), weekend_clock());
    transport.force_status(Some(503));

    for _ in 0..3 {
        let error = client
            .limit_pool(LimitPoolKind::Up)
            .await
            .expect_err("上游 503 要报错");
        assert!(matches!(error, MarketError::Upstream { .. }), "{error}");
    }
    let health = client.health();
    assert_eq!(health.state, "open", "连续 3 次失败熔断打开");
    assert_eq!(health.requests, 3);
    assert_eq!(transport.calls(), 3);

    // 打开期间不打上游。
    let error = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect_err("熔断打开且无缓存");
    assert!(matches!(error, MarketError::Upstream { .. }), "{error}");
    assert_eq!(transport.calls(), 3, "熔断打开期间不能再打上游");
    assert_eq!(client.health().skips, 1);
}

#[tokio::test]
async fn a_half_open_probe_recovers_the_breaker() {
    let config = Push2exConfig {
        breaker: BreakerConfig {
            failure_threshold: 1,
            cooldown: Duration::ZERO,
            max_cooldown: Duration::ZERO,
        },
        ..Push2exConfig::default()
    };
    let (client, transport) = push2ex_client(
        vec![(
            "getTopicZTPool",
            FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
        )],
        config,
        weekend_clock(),
    );
    transport.force_status(Some(503));
    client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect_err("第一次失败即打开");
    assert_eq!(client.health().state, "open");

    // 冷却 0：下一次就是 half-open 探测；探针成功 → 熔断关闭。
    transport.force_status(None);
    let body = client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect("探测成功");
    let health = client.health();
    assert_eq!(health.state, "closed");
    assert_eq!(health.consecutive_failures, 0);
    assert_eq!(transport.calls(), 2, "探测请求真的打到了上游");
    assert_eq!(body["count"], 3);
}

// ---------------------------------------------------------------- 盘口异动

#[tokio::test]
async fn unusual_maps_type_codes_and_passes_raw_info_through() {
    let (client, transport) = push2ex_client(
        vec![(
            "getAllStockChanges",
            FakeResponse::ok(fixture("unusual_8193.json")),
        )],
        Push2exConfig::default(),
        clock_at("2026-11-29T10:12:31"),
    );

    let body = client
        .unusual(&[UnusualKind::BigBuy], DEFAULT_UNUSUAL_LIMIT)
        .await
        .expect("大笔买入");
    assert_eq!(body["stale"], false);
    assert_eq!(body["source"], "eastmoney");
    assert_eq!(body["as_of"], "2026-11-29T10:12:31.000+08:00");
    assert_eq!(body["types"], json!(["big_buy"]));
    assert_eq!(body["count"], 3);
    let item = &body["items"][0];
    assert_eq!(item["time"], "14:55:30");
    assert_eq!(item["symbol"], "002548.SZ");
    assert_eq!(item["name"], "金新农");
    assert_eq!(item["type"], "big_buy");
    assert_eq!(item["type_code"], 8193);
    // `i` 的格式按类型而异：原样透传，不猜语义。
    assert_eq!(item["info"], "988400,4.87000,-0.086304,4813508.00");

    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("/getAllStockChanges?"), "{url}");
    assert!(url.contains("dpt=wzchanges"), "{url}");
    assert!(url.contains("type=8193"), "{url}");
    assert!(url.contains("pageindex=0"), "{url}");
    assert!(url.contains("pagesize=50"), "默认 limit=50：{url}");
}

#[tokio::test]
async fn unusual_multi_type_merges_codes_and_filters_rows() {
    let (client, transport) = push2ex_client(
        vec![(
            "getAllStockChanges",
            FakeResponse::ok(fixture("unusual_multi.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .unusual(&[UnusualKind::SealUp, UnusualKind::BigBuy], 200)
        .await
        .expect("多类型异动");
    // 请求顺序即 type 参数顺序；录制 fixture 只有 8193 的行，不会混进 4。
    assert_eq!(body["types"], json!(["seal_up", "big_buy"]));
    assert_eq!(body["count"], 4);
    assert!(
        body["items"]
            .as_array()
            .is_some_and(|items| items.iter().all(|item| item["type"] == "big_buy"))
    );
    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("type=4,8193"), "{url}");
    assert!(url.contains("pagesize=200"), "{url}");
}

#[tokio::test]
async fn unusual_drops_rows_of_unrequested_or_unknown_types() {
    let payload = json!({
        "rc": 0,
        "data": {
            "allstock": [
                unusual_row("002548", 0, "金新农", 8193, 145_530),
                unusual_row("603019", 1, "中科曙光", 4, 145_529),
                unusual_row("999999", 0, "未知类型", 9_999, 145_528),
                json!({ "m": 0, "n": "无代码", "t": 8193, "tm": 145_527, "i": "x" }),
            ],
            "tc": 4,
        },
    });
    let (client, _transport) = push2ex_client(
        vec![("getAllStockChanges", FakeResponse::ok(payload.to_string()))],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .unusual(&[UnusualKind::BigBuy], DEFAULT_UNUSUAL_LIMIT)
        .await
        .expect("过滤");
    assert_eq!(body["count"], 1, "只要请求的大笔买入");
    assert_eq!(body["items"][0]["symbol"], "002548.SZ");
    assert_eq!(body["items"][0]["type"], "big_buy");
}

#[tokio::test]
async fn unusual_limit_is_clamped_to_one_through_two_hundred() {
    let (client, transport) = push2ex_client(
        vec![(
            "getAllStockChanges",
            FakeResponse::ok(fixture("unusual_8193.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let lowest = client
        .unusual(&[UnusualKind::BigBuy], 0)
        .await
        .expect("limit 0 兜底");
    assert_eq!(lowest["count"], 1);
    let highest = client
        .unusual(&[UnusualKind::BigBuy], 9_999)
        .await
        .expect("limit 超限兜底");
    assert_eq!(highest["count"], 3, "录制 fixture 只有 3 行");

    let urls = transport.urls();
    let lowest_url = &urls[0];
    let highest_url = &urls[1];
    assert!(lowest_url.contains("pagesize=1"), "{lowest_url}");
    assert!(highest_url.contains("pagesize=200"), "{highest_url}");
}

#[tokio::test]
async fn unusual_without_kinds_requests_all_twenty_two_types() {
    let (client, transport) = push2ex_client(
        vec![(
            "getAllStockChanges",
            FakeResponse::ok(fixture("unusual_8201.json")),
        )],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client
        .unusual(&[], DEFAULT_UNUSUAL_LIMIT)
        .await
        .expect("全部类型");
    let slugs: Vec<&str> = UnusualKind::all().iter().map(|kind| kind.slug()).collect();
    assert_eq!(body["types"], json!(slugs), "types 回显全部 22 个 slug");
    assert_eq!(body["count"], 3);
    assert_eq!(body["items"][0]["type"], "rocket");

    let codes = UnusualKind::all()
        .iter()
        .map(|kind| kind.code().to_string())
        .collect::<Vec<_>>()
        .join(",");
    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains(&format!("type={codes}")), "{url}");
}

// ---------------------------------------------------------------- 昨日涨停池

#[tokio::test]
async fn yesterday_pool_maps_previous_fields() {
    let payload = pool_page(
        vec![
            yesterday_row("000158", "常山北明"),
            yesterday_row("002197", "证通电子"),
        ],
        20_261_127,
        2,
    );
    let (client, transport) = push2ex_client(
        vec![("getYesterdayZTPool", FakeResponse::ok(payload.to_string()))],
        Push2exConfig::default(),
        weekend_clock(),
    );

    let body = client.yesterday_limit_up_pool().await.expect("昨日涨停池");
    assert_eq!(body["kind"], "previous");
    assert_eq!(body["date"], "2026-11-27", "date 是上一交易日");
    assert_eq!(body["requested_date"], "2026-11-29");
    assert_eq!(body["count"], 2);
    let item = &body["items"][0];
    assert_eq!(item["symbol"], "000158.SZ");
    assert_eq!(item["change_pct"], 3.5, "change_pct = 今日涨跌幅（zdp）");
    assert_eq!(item["boards"], 2, "boards = 昨日连板数（ylbc）");
    assert_eq!(item["first_seal_time"], "09:30:00", "首封取 yfbt");
    assert_eq!(item["limit_price"], 16.8);
    assert_eq!(item["amplitude"], 6.0);

    let url = transport.urls().first().cloned().expect("有请求");
    assert!(url.contains("/getYesterdayZTPool?"), "{url}");
    assert!(url.contains("sort=zs:desc"), "{url}");
    assert!(url.contains("date=20261129"), "{url}");
}

// ---------------------------------------------------------------- 错误分类

/// 用一条响应跑一次涨停池，返回错误。
async fn up_pool_error(body: &str) -> MarketError {
    let transport = FakeTransport::new(vec![(
        "getTopicZTPool".to_owned(),
        FakeResponse::ok(body.to_owned()),
    )]);
    let client = Push2exClient::with_clock(
        Arc::new(transport),
        Push2exConfig::default(),
        weekend_clock(),
    );
    client
        .limit_pool(LimitPoolKind::Up)
        .await
        .expect_err("应该报错")
}

#[tokio::test]
async fn unknown_response_shapes_are_classified_as_invalid() {
    // 不是 JSON。
    let error = up_pool_error("not-json").await;
    assert!(matches!(error, MarketError::Invalid { .. }), "{error}");

    // data.pool 不是数组。
    let error = up_pool_error(
        &json!({ "rc": 0, "data": { "pool": "oops", "qdate": 20_261_127, "tc": 0 } }).to_string(),
    )
    .await;
    assert!(matches!(error, MarketError::Invalid { .. }), "{error}");

    // 缺 data.tc（无法确认分页是否收齐）。
    let error =
        up_pool_error(&json!({ "rc": 0, "data": { "pool": [], "qdate": 20_261_127 } }).to_string())
            .await;
    assert!(matches!(error, MarketError::Invalid { .. }), "{error}");
}

// ---------------------------------------------------------------- provider 适配

#[tokio::test]
async fn eastmoney_provider_delegates_to_push2ex_with_the_injected_transport() {
    let yesterday = pool_page(vec![yesterday_row("000158", "常山北明")], 20_261_127, 1);
    let transport = FakeTransport::new(vec![
        (
            "getTopicZTPool".to_owned(),
            FakeResponse::ok(fixture("zt_pool_weekend_fallback.json")),
        ),
        (
            "getAllStockChanges".to_owned(),
            FakeResponse::ok(fixture("unusual_8201.json")),
        ),
        (
            "getYesterdayZTPool".to_owned(),
            FakeResponse::ok(yesterday.to_string()),
        ),
    ]);
    let provider =
        EastmoneyProvider::with_transport(Arc::new(transport.clone()), EastmoneyConfig::default());

    let pools = provider
        .ashare_limit_pools(LimitPoolKind::Up)
        .await
        .expect("涨停池");
    assert_eq!(pools["kind"], "up");
    assert_eq!(pools["count"], 3);
    assert_eq!(pools["items"][0]["symbol"], "000158.SZ");

    let unusual = provider
        .ashare_unusual(&[UnusualKind::Rocket], 20)
        .await
        .expect("异动");
    assert_eq!(unusual["types"], json!(["rocket"]));
    assert_eq!(unusual["count"], 3);
    assert_eq!(unusual["items"][0]["type"], "rocket");

    let previous = provider
        .ashare_yesterday_limit_up_pool()
        .await
        .expect("昨日涨停池");
    assert_eq!(previous["kind"], "previous");
    assert_eq!(previous["count"], 1);

    // `previous` 是内部值，外部方法防御性拒绝。
    let error = provider
        .ashare_limit_pools(LimitPoolKind::Previous)
        .await
        .expect_err("previous 不是对外 kind");
    assert!(matches!(error, MarketError::Invalid { .. }), "{error}");
}

#[tokio::test]
async fn source_chain_delegates_the_push2ex_methods_to_the_primary() {
    let yesterday = pool_page(vec![yesterday_row("000158", "常山北明")], 20_261_127, 1);
    let transport: Arc<dyn HttpTransport> = Arc::new(FakeTransport::new(vec![
        (
            "getTopicZBPool".to_owned(),
            FakeResponse::ok(fixture("zb_pool_page0.json")),
        ),
        (
            "getAllStockChanges".to_owned(),
            FakeResponse::ok(fixture("unusual_8201.json")),
        ),
        (
            "getYesterdayZTPool".to_owned(),
            FakeResponse::ok(yesterday.to_string()),
        ),
    ]));
    let chain = SourceChain::with_transport(transport, ChainConfig::default());

    assert_eq!(
        chain
            .ashare_limit_pools(LimitPoolKind::Broken)
            .await
            .expect("链委托炸板池")["kind"],
        "broken"
    );
    assert_eq!(
        chain
            .ashare_unusual(&[UnusualKind::Rocket], 20)
            .await
            .expect("链委托异动")["count"],
        3
    );
    assert_eq!(
        chain
            .ashare_yesterday_limit_up_pool()
            .await
            .expect("链委托昨日池")["kind"],
        "previous"
    );
}

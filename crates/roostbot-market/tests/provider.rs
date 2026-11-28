//! 东方财富数据源的**离线**集成测试：所有上游响应都是 `tests/fixtures/` 里
//! 录制的真实响应，注入的 `FakeTransport` 按 URL 片段回放，一次网络都不打。
//!
//! 覆盖：快照单位换算、K 线 / 分时解析、secid 映射（美股 / 美股指数 / A 股 /
//! A 股指数）、未知标的走搜索、错误分类、缓存二次命中、过期缓存 stale 降级、
//! 信封时间格式、bars 协议形状。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::DateTime;
use roostbot_market::secid::{builtin_secid, secid_from_suffix};
use roostbot_market::{
    BarsQuery, EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport, InstrumentKind,
    MarketError, MarketProvider, SnapshotKind,
};
use serde_json::Value;

// ---------------------------------------------------------------- 假传输

#[derive(Debug, Clone)]
struct FakeResponse {
    status: u16,
    body: String,
    retry_after_secs: Option<u64>,
}

impl FakeResponse {
    fn ok(fixture: &str) -> Self {
        Self {
            status: 200,
            body: fixture.to_owned(),
            retry_after_secs: None,
        }
    }

    fn status(status: u16, retry_after_secs: Option<u64>) -> Self {
        Self {
            status,
            body: "{}".to_owned(),
            retry_after_secs,
        }
    }
}

#[derive(Debug, Clone)]
struct FakeTransport {
    routes: Vec<(String, FakeResponse)>,
    urls: Arc<Mutex<Vec<String>>>,
    counts: Arc<Mutex<HashMap<String, usize>>>,
    /// 设置后所有请求都返回这个状态（用来模拟"第一次成功、第二次上游挂掉"）。
    forced_status: Arc<Mutex<Option<u16>>>,
}

impl FakeTransport {
    fn new(routes: Vec<(String, FakeResponse)>) -> Self {
        Self {
            routes,
            urls: Arc::new(Mutex::new(Vec::new())),
            counts: Arc::new(Mutex::new(HashMap::new())),
            forced_status: Arc::new(Mutex::new(None)),
        }
    }

    fn force_status(&self, status: Option<u16>) {
        *self.forced_status.lock().expect("forced_status 锁") = status;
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
        if let Some(status) = *self.forced_status.lock().expect("forced_status 锁") {
            return Ok(HttpResponse {
                status,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            });
        }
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
                    retry_after_secs: response.retry_after_secs,
                });
            }
        }
        // 没录制到的 URL 一律 404：测试里出现它就是用例写漏了。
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

fn config() -> EastmoneyConfig {
    EastmoneyConfig::default()
}

fn provider(routes: Vec<(String, FakeResponse)>) -> (EastmoneyProvider, FakeTransport) {
    let transport = FakeTransport::new(routes);
    let provider = EastmoneyProvider::with_transport(Arc::new(transport.clone()), config());
    (provider, transport)
}

fn snapshots_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![
        (
            "qt/stock/get?secid=105.AAPL".to_owned(),
            FakeResponse::ok(&fixture("snapshot_aapl.json")),
        ),
        (
            "qt/stock/get?secid=100.SPX".to_owned(),
            FakeResponse::ok(&fixture("snapshot_spx.json")),
        ),
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            FakeResponse::ok(&fixture("snapshot_600519.json")),
        ),
        (
            "qt/stock/get?secid=0.000001".to_owned(),
            FakeResponse::ok(&fixture("snapshot_000001_stock.json")),
        ),
        (
            "qt/stock/get?secid=106.JPM".to_owned(),
            FakeResponse::ok(&fixture("snapshot_jpm.json")),
        ),
        (
            "suggest/get?input=JPM".to_owned(),
            FakeResponse::ok(&fixture("search_jpm.json")),
        ),
        (
            "suggest/get?input=zzzznotareal".to_owned(),
            FakeResponse::ok(&fixture("search_empty.json")),
        ),
        (
            "suggest/get?input=ZZZZNOTAREAL".to_owned(),
            FakeResponse::ok(&fixture("search_empty.json")),
        ),
        (
            "suggest/get?input=apple".to_owned(),
            FakeResponse::ok(&fixture("search_apple.json")),
        ),
    ])
}

fn row(envelope: &Value) -> &Value {
    &envelope["snapshots"][0]
}

fn assert_envelope(envelope: &Value) {
    assert_eq!(envelope["stale"], false, "{envelope}");
    assert!(envelope.get("as_of").is_some(), "信封必须有 as_of");
    let as_of = envelope["as_of"].as_str().expect("as_of 是字符串");
    DateTime::parse_from_rfc3339(as_of)
        .unwrap_or_else(|err| panic!("as_of 不是 RFC 3339：{as_of} {err}"));
    for field in ["as_of", "stale", "source"] {
        assert!(envelope.get(field).is_some(), "信封缺 {field}: {envelope}");
    }
}

// ---------------------------------------------------------------- 快照

#[tokio::test]
async fn snapshot_divides_by_decimal_and_keeps_ms_time() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("快照成功");
    assert_envelope(&envelope);
    assert_eq!(envelope["source"], "eastmoney");
    assert_eq!(envelope["count"], 1);

    let row = row(&envelope);
    assert_eq!(row["symbol"], "AAPL");
    assert_eq!(row["name"], "苹果");
    assert_eq!(row["currency"], "USD");
    assert_eq!(row["asset_class"], "equity");
    // f43=358700, decimal=3 → 358.7
    assert_eq!(row["price"], 358.7);
    // f169=3120 → 3.12；f170=88 → 0.88%
    assert_eq!(row["change"], 3.12);
    assert_eq!(row["change_percent"], 0.88);
    assert_eq!(row["previous_close"], 355.58);
    assert_eq!(row["open"], 358.44);
    assert_eq!(row["high"], 359.5);
    assert_eq!(row["low"], 355.64);
    assert_eq!(row["volume"], 16_583_001_i64);
    // f162=0（东方财富对美股不给 PE）→ null，不能把 0 当"市盈率 0 倍"。
    assert!(row["pe_ratio"].is_null(), "{}", row["pe_ratio"]);
    assert_eq!(row["pb_ratio"], 46.5);
    // 行内 as_of 保留 epoch ms（前端 dateStrInTz 按数字读），同时给带时区的 ISO。
    assert_eq!(row["as_of"], 1_795_802_399_000_i64);
    let iso = row["as_of_iso"].as_str().expect("as_of_iso");
    assert!(iso.contains("-05:00") || iso.contains("-04:00"), "{iso}");
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("secid=105.AAPL"))
    );
}

#[tokio::test]
async fn us_index_uses_the_index_mapping_and_asset_class() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Indexes, &["GSPC".to_owned()])
        .await
        .expect("指数快照成功");
    let row = row(&envelope);
    assert_eq!(row["asset_class"], "index");
    assert_eq!(row["currency"], "USD");
    // f43=729749, decimal=2 → 7297.49；f169=11471 → 114.71；f170=160 → 1.6%
    assert_eq!(row["price"], 7297.49);
    assert_eq!(row["change"], 114.71);
    assert_eq!(row["change_percent"], 1.6);
    // 指数没有成交额 / 市值 / PE：上游给 0，对外是 null。
    assert!(row["amount"].is_null());
    assert!(row["market_cap"].is_null());
    assert!(row["pe_ratio"].is_null());
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("secid=100.SPX")),
        "GSPC 必须映射到 100.SPX"
    );
}

#[tokio::test]
async fn a_share_snapshot_uses_cny_and_shanghai_suffix() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
        .await
        .expect("A 股快照成功");
    let row = row(&envelope);
    assert_eq!(row["currency"], "CNY");
    assert_eq!(row["name"], "贵州茅台");
    // f43=147236, decimal=2 → 1472.36
    assert_eq!(row["price"], 1472.36);
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("secid=1.600519"))
    );
}

// ---------------------------------------------------------------- 资金流

fn fund_flow_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            fixture_row_body("snapshot_600519_depth.json"),
        ),
        (
            "qt/stock/get?secid=105.AAPL".to_owned(),
            fixture_row_body("snapshot_aapl_depth.json"),
        ),
        (
            "qt/stock/get?secid=100.SPX".to_owned(),
            fixture_row_body("snapshot_spx.json"),
        ),
        (
            "fflow/daykline/get".to_owned(),
            fixture_row_body("fundflow_600519.json"),
        ),
    ])
}

/// A 股快照带资金流：净额单位元、占比百分数、主力 = 大单 + 超大单。
#[tokio::test]
async fn a_share_snapshot_carries_fund_flow() {
    let (provider, transport) = fund_flow_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
        .await
        .expect("快照成功");
    let row = row(&envelope);
    let flow = &row["fund_flow"];
    assert_eq!(flow["main_net"], -99_238_944.0);
    assert_eq!(flow["super_large"], -76_935_872.0);
    assert_eq!(flow["large"], -22_303_072.0);
    assert_eq!(flow["medium"], 99_632_176.0);
    assert_eq!(flow["small"], -393_239.0);
    assert_eq!(flow["main_net_percent"], -1.70);
    // 旧字段 / 新盘口字段都不受影响。
    assert_eq!(row["price"], 1472.36);
    assert_eq!(row["change_percent"], 0.23);
    assert_eq!(row["bids"][0]["price"], 1472.32);
    let url = transport
        .urls()
        .into_iter()
        .find(|url| url.contains("fflow/daykline/get"))
        .expect("取过资金流");
    assert!(url.contains("lmt=1"), "{url}");
    assert!(url.contains("secid=1.600519"), "{url}");
}

/// 美股不给资金流：字段省略，而且**不去打**资金流端点（省一次请求）。
#[tokio::test]
async fn us_snapshot_omits_fund_flow_and_skips_the_request() {
    let (provider, transport) = fund_flow_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("快照成功");
    let row = row(&envelope);
    assert!(row.get("fund_flow").is_none(), "{row}");
    assert_eq!(row["price"], 358.54);
    assert_eq!(transport.count("fflow/daykline/get"), 0);
}

/// 指数也不给资金流（个股口径的字段不该套到指数上）。
#[tokio::test]
async fn index_snapshot_omits_fund_flow_and_skips_the_request() {
    let (provider, transport) = fund_flow_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Indexes, &["GSPC".to_owned()])
        .await
        .expect("指数快照成功");
    let row = row(&envelope);
    assert!(row.get("fund_flow").is_none(), "{row}");
    assert_eq!(row["asset_class"], "index");
    assert_eq!(transport.count("fflow/daykline/get"), 0);
}

/// 资金流端点挂了（404 / 非 JSON）不能拖垮快照：字段省略，快照照旧成功。
#[tokio::test]
async fn broken_fund_flow_does_not_break_the_snapshot() {
    let (provider, _transport) = provider(vec![
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            fixture_row_body("snapshot_600519_depth.json"),
        ),
        (
            "fflow/daykline/get".to_owned(),
            FakeResponse {
                status: 500,
                body: "not json".to_owned(),
                retry_after_secs: None,
            },
        ),
    ]);
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
        .await
        .expect("资金流是可选块");
    assert_envelope(&envelope);
    let row = row(&envelope);
    assert!(row.get("fund_flow").is_none(), "{row}");
    assert_eq!(row["price"], 1472.36);
    // 可选块的失败不进健康度：上游仍然 ok。
    assert_eq!(provider.health().upstream(), "ok");
}

// ---------------------------------------------------------------- 逐笔

fn fixture_row_body(name: &str) -> FakeResponse {
    FakeResponse::ok(&fixture(name))
}

/// A 股逐笔：最新在前 → 解析后按时间升序；`volume_unit=lot`；as_of 是最后一笔。
#[tokio::test]
async fn details_are_sorted_ascending_and_anchored_to_the_quote() {
    let (provider, transport) = provider(vec![
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            fixture_row_body("snapshot_600519_depth.json"),
        ),
        (
            "qt/stock/details/get".to_owned(),
            fixture_row_body("details_600519.json"),
        ),
    ]);
    let data = provider
        .details(InstrumentKind::Stock, "600519.SH", 10)
        .await
        .expect("逐笔成功");
    assert_envelope(&data);
    assert_eq!(data["source"], "eastmoney");
    // 快照行一样回显"请求的写法"（规范化后保留后缀）。
    assert_eq!(data["symbol"], "600519.SH");
    assert_eq!(data["count"], 10);
    assert_eq!(data["volume_unit"], "lot");
    assert_eq!(data["as_of"], "2026-11-27T15:25:54.000+08:00");

    let details = data["details"].as_array().expect("details");
    assert_eq!(details.len(), 10);
    // 升序：最早 14:56:57、最新 15:25:54（上游给的是倒序）。
    assert_eq!(details[0]["time_iso"], "2026-11-27T14:56:57.000+08:00");
    assert_eq!(details[0]["price"], 1476.0);
    assert_eq!(details[0]["volume"], 14);
    assert_eq!(details[0]["side"], "sell");
    assert_eq!(details[9]["time_iso"], "2026-11-27T15:25:54.000+08:00");
    assert_eq!(details[9]["volume"], 1);
    // time 是 Unix 毫秒（与 K 线同一个协议单位）。
    let time = details[9]["time"].as_i64().expect("time");
    assert_eq!(
        time,
        DateTime::parse_from_rfc3339("2026-11-27T15:25:54+08:00")
            .expect("合法时间")
            .timestamp_millis()
    );

    let url = transport
        .urls()
        .into_iter()
        .find(|url| url.contains("details/get"))
        .expect("发过逐笔请求");
    assert!(url.contains("pz=10"), "{url}");
    assert!(url.contains("secid=1.600519"), "{url}");
    assert!(url.contains("po=1"), "{url}");
}

/// 美股逐笔：北京 22:30（开盘）落在锚点前一天，02:00（收盘）落在锚点当天；
/// 量按股（`volume_unit=share`），时区报美东。
#[tokio::test]
async fn us_details_use_shares_and_the_us_session_date() {
    let (provider, _transport) = provider(vec![
        (
            "qt/stock/get?secid=105.AAPL".to_owned(),
            fixture_row_body("snapshot_aapl_depth.json"),
        ),
        (
            "qt/stock/details/get".to_owned(),
            fixture_row_body("details_aapl.json"),
        ),
    ]);
    let data = provider
        .details(InstrumentKind::Stock, "AAPL", 10)
        .await
        .expect("逐笔成功");
    assert_eq!(data["volume_unit"], "share");
    let details = data["details"].as_array().expect("details");
    assert_eq!(details.len(), 10);
    // 11-27 是感恩节次日（半日市）：最后一笔是美东 13:00:01。
    assert_eq!(details[9]["time_iso"], "2026-11-27T13:00:01.000-05:00");
    // 同一秒内保持上游顺序（stable sort）：358.540 的两笔成交分别在 13:00:01。
    assert_eq!(details[8]["price"], 358.54);
    assert_eq!(details[8]["volume"], 3_568_485_i64);
    assert_eq!(details[9]["price"], 358.54);
    assert_eq!(details[9]["volume"], 227_923_i64);
    assert_eq!(details[0]["time_iso"], "2026-11-27T13:00:00.000-05:00");
}

/// 停牌 / 无成交：`count: 0` 的空数组，不是错误，也不是 404；
/// `as_of` 退回调用的锚点（行情时间）。
#[tokio::test]
async fn empty_details_is_an_empty_array_not_an_error() {
    let (provider, _transport) = provider(vec![
        (
            "qt/stock/get?secid=0.430047".to_owned(),
            fixture_row_body("snapshot_600519_depth.json"),
        ),
        (
            "qt/stock/details/get".to_owned(),
            fixture_row_body("details_empty.json"),
        ),
    ]);
    let data = provider
        .details(InstrumentKind::Stock, "430047.BJ", 5)
        .await
        .expect("逐笔成功");
    assert_eq!(data["count"], 0);
    assert_eq!(data["details"], serde_json::json!([]));
    assert_eq!(data["as_of"], "2026-11-27T16:11:54.000+08:00");
}

/// `limit` 要落到上游的 `pz`，并夹在 1..=100（上游 150 起返回空数组）。
#[tokio::test]
async fn details_limit_is_clamped_and_forwarded() {
    let (provider, transport) = provider(vec![
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            fixture_row_body("snapshot_600519_depth.json"),
        ),
        (
            "qt/stock/details/get".to_owned(),
            fixture_row_body("details_600519.json"),
        ),
    ]);
    for (limit, expected) in [(500_u32, "pz=100"), (0, "pz=1"), (7, "pz=7")] {
        provider
            .details(InstrumentKind::Stock, "600519.SH", limit)
            .await
            .expect("逐笔成功");
        let url = transport
            .urls()
            .into_iter()
            .filter(|url| url.contains("details/get"))
            .next_back()
            .expect("发过逐笔请求");
        assert!(url.contains(expected), "limit={limit} url={url}");
    }
}

// ---------------------------------------------------------------- 五档

fn depth_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![
        (
            "qt/stock/get?secid=1.600519".to_owned(),
            FakeResponse::ok(&fixture("snapshot_600519_depth.json")),
        ),
        (
            "qt/stock/get?secid=105.AAPL".to_owned(),
            FakeResponse::ok(&fixture("snapshot_aapl_depth.json")),
        ),
        (
            "qt/stock/get?secid=0.300663".to_owned(),
            FakeResponse::ok(&fixture("snapshot_limit_up_depth.json")),
        ),
    ])
}

/// 快照请求要带上五档的组选择子 `f531`：只请求 `f11`-`f40` 时上游返回空 data。
#[tokio::test]
async fn snapshot_request_asks_for_the_order_book_group() {
    let (provider, transport) = depth_provider();
    provider
        .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
        .await
        .expect("快照成功");
    let url = transport
        .urls()
        .into_iter()
        .find(|url| url.contains("qt/stock/get?secid=1.600519"))
        .expect("发过快照请求");
    assert!(url.contains("f531"), "{url}");
}

/// A 股快照带五档：价格 ÷ `10^f59`，量是手，买一最近。
#[tokio::test]
async fn a_share_snapshot_carries_the_order_book() {
    let (provider, _transport) = depth_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
        .await
        .expect("快照成功");
    let row = row(&envelope);
    let bids = row["bids"].as_array().expect("bids");
    let asks = row["asks"].as_array().expect("asks");
    assert_eq!(bids.len(), 5);
    assert_eq!(asks.len(), 5);
    assert_eq!(bids[0]["price"], 1472.32);
    assert_eq!(bids[0]["volume"], 1);
    assert_eq!(asks[0]["price"], 1472.36);
    assert_eq!(asks[4]["price"], 1473.68);
    // 旧字段一个都不能变。
    assert_eq!(row["price"], 1472.36);
    assert_eq!(row["name"], "贵州茅台");
    assert_eq!(row["volume"], 39_808_i64);
}

/// 美股没有盘口：`bids` / `asks` 整块省略（不是 `[]`、不是 0）。
#[tokio::test]
async fn us_snapshot_has_no_order_book_fields() {
    let (provider, _transport) = depth_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("快照成功");
    let row = row(&envelope);
    assert!(row.get("bids").is_none(), "{row}");
    assert!(row.get("asks").is_none(), "{row}");
    assert_eq!(row["price"], 358.54);
}

/// 涨停时卖档整侧为 0：只省略 `asks`，买盘 5 档仍在。
#[tokio::test]
async fn limit_up_snapshot_omits_the_ask_side_only() {
    let (provider, _transport) = depth_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["300663.SZ".to_owned()])
        .await
        .expect("快照成功");
    let row = row(&envelope);
    assert!(row.get("asks").is_none(), "{row}");
    let bids = row["bids"].as_array().expect("买盘");
    assert_eq!(bids.len(), 5);
    assert_eq!(bids[0]["price"], 6.64);
    assert_eq!(bids[0]["volume"], 49_265);
}

#[tokio::test]
async fn a_share_sz_stock_maps_to_market_zero() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["000001.SZ".to_owned()])
        .await
        .expect("深市快照成功");
    let row = row(&envelope);
    assert_eq!(row["price"], 12.23);
    assert_eq!(row["change"], -0.22);
    assert_eq!(row["change_percent"], -1.77);
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("secid=0.000001"))
    );
}

#[tokio::test]
async fn a_share_index_is_not_the_stock_with_the_same_code() {
    assert_eq!(
        builtin_secid(InstrumentKind::Index, "000001").map(|id| id.as_id()),
        Some("1.000001".to_owned())
    );
    assert_eq!(
        builtin_secid(InstrumentKind::Stock, "000001").map(|id| id.as_id()),
        Some("0.000001".to_owned())
    );
    assert_eq!(
        builtin_secid(InstrumentKind::Index, "000300").map(|id| id.as_id()),
        Some("1.000300".to_owned())
    );
    assert_eq!(
        builtin_secid(InstrumentKind::Index, "399001").map(|id| id.as_id()),
        Some("0.399001".to_owned())
    );
    assert_eq!(
        secid_from_suffix("000001.SH").map(|id| id.as_id()),
        Some("1.000001".to_owned())
    );
}

// ---------------------------------------------------------------- 日线 / K 线

fn daily_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![
        (
            "kline/get?secid=105.AAPL".to_owned(),
            FakeResponse::ok(&fixture("kline_aapl_daily.json")),
        ),
        (
            "kline/get?secid=1.000300".to_owned(),
            FakeResponse::ok(&fixture("kline_000300_daily.json")),
        ),
    ])
}

#[tokio::test]
async fn daily_parses_open_close_high_low_rows() {
    let (provider, transport) = daily_provider();
    let envelope = provider
        .daily(InstrumentKind::Stock, "AAPL", 5)
        .await
        .expect("日线成功");
    assert_envelope(&envelope);
    assert_eq!(envelope["currency"], "USD");
    assert_eq!(envelope["timezone"], "America/New_York");
    assert_eq!(envelope["price_treatment"], "adjusted");
    assert_eq!(envelope["count"], 5);

    let rows = envelope["data"].as_array().expect("bars 数组");
    assert_eq!(rows.len(), 5);
    let first = &rows[0];
    assert_eq!(first["open"], 352.865);
    assert_eq!(first["close"], 342.56);
    assert_eq!(first["high"], 354.34);
    assert_eq!(first["low"], 340.56);
    assert_eq!(first["volume"], 80_692_545_i64);
    assert!(first["time"].as_i64().unwrap_or(0) > 0);
    assert_eq!(first["time_iso"], "2026-11-20T00:00:00.000-05:00");
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("klt=101") && url.contains("lmt=5")),
        "日线必须用 klt=101、lmt=days"
    );
}

#[tokio::test]
async fn daily_index_is_in_shanghai_time() {
    let (provider, _) = daily_provider();
    let envelope = provider
        .daily(InstrumentKind::Index, "000300.SH", 3)
        .await
        .expect("指数日线成功");
    assert_eq!(envelope["timezone"], "Asia/Shanghai");
    let rows = envelope["data"].as_array().expect("bars 数组");
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["close"], 4063.06);
    assert_eq!(rows[2]["time_iso"], "2026-11-27T00:00:00.000+08:00");
}

#[tokio::test]
async fn daily_range_filters_by_from_and_to() {
    let (provider, _) = daily_provider();
    let envelope = provider
        .daily_range(
            InstrumentKind::Stock,
            "AAPL",
            Some("2026-11-24"),
            Some("2026-11-25"),
        )
        .await
        .expect("范围日线成功");
    let rows = envelope["data"].as_array().expect("bars 数组");
    assert_eq!(rows.len(), 2, "只有 11-24 与 11-25");
    assert_eq!(rows[0]["time_iso"], "2026-11-24T00:00:00.000-05:00");
    assert_eq!(rows[1]["time_iso"], "2026-11-25T00:00:00.000-05:00");
}

// ---------------------------------------------------------------- 分时

fn trends_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![(
        "trends2/get?secid=105.AAPL".to_owned(),
        FakeResponse::ok(&fixture("trends_aapl.json")),
    )])
}

#[tokio::test]
async fn intraday_parses_beijing_timestamps_into_venue_time() {
    let (provider, transport) = trends_provider();
    let envelope = provider
        .intraday(InstrumentKind::Stock, "AAPL", "1min")
        .await
        .expect("分时成功");
    assert_envelope(&envelope);
    let data = &envelope;
    assert_eq!(data["interval"], "1min");
    assert_eq!(data["timezone"], "America/New_York");
    assert_eq!(data["currency"], "USD");
    let rows = data["data"].as_array().expect("分时数组");
    assert_eq!(rows.len(), 211);
    let first = &rows[0];
    // 22:30 北京 = 09:30 美东。
    assert_eq!(first["time_iso"], "2026-11-27T09:30:00.000-05:00");
    assert_eq!(first["open"], 358.44);
    assert_eq!(first["close"], 358.8);
    assert_eq!(first["high"], 358.84);
    assert_eq!(first["low"], 358.36);
    assert_eq!(first["volume"], 736_424_i64);
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("trends2/get"))
    );
}

#[tokio::test]
async fn intraday_aggregates_to_the_requested_interval() {
    let (provider, _) = trends_provider();
    let envelope = provider
        .intraday(InstrumentKind::Stock, "AAPL", "5min")
        .await
        .expect("5 分钟分时成功");
    let data = &envelope;
    assert_eq!(data["interval"], "5min");
    let rows = data["data"].as_array().expect("分时数组");
    assert_eq!(
        rows.len(),
        43,
        "211 根 1 分钟 → 43 根 5 分钟（最后不足一组）"
    );
    assert_eq!(rows[0]["time_iso"], "2026-11-27T09:30:00.000-05:00");
}

// ---------------------------------------------------------------- 搜索 / secid 反查

#[tokio::test]
async fn search_maps_eastmoney_results_to_frontend_shape() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider.search("apple", 10).await.expect("搜索成功");
    assert_envelope(&envelope);
    let results = envelope["results"].as_array().expect("results");
    assert_eq!(envelope["count"], results.len());
    let first = &results[0];
    assert_eq!(first["symbol"], "AAPL");
    assert_eq!(first["name"], "苹果");
    assert_eq!(first["exchangeShortName"], "NASDAQ");
    assert_eq!(first["stockExchange"], "NASDAQ");
    assert_eq!(first["currency"], "USD");
    assert_eq!(first["secid"], "105.AAPL");
    assert!(
        transport
            .urls()
            .iter()
            .any(|url| url.contains("suggest/get?input=apple"))
    );
}

#[tokio::test]
async fn search_without_hits_is_an_empty_result_not_an_error() {
    let (provider, _) = snapshots_provider();
    let envelope = provider
        .search("zzzznotareal", 10)
        .await
        .expect("空搜索也是成功");
    assert_eq!(envelope["count"], 0);
    assert_eq!(envelope["results"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn unknown_ticker_is_resolved_through_search_then_snapshotted() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider
        .snapshots(SnapshotKind::Stocks, &["JPM".to_owned()])
        .await
        .expect("JPM 应通过搜索反查");
    assert_eq!(row(&envelope)["price"], 323.31);
    let urls = transport.urls();
    let search_at = urls
        .iter()
        .position(|url| url.contains("suggest/get?input=JPM"))
        .expect("先搜索");
    let snapshot_at = urls
        .iter()
        .position(|url| url.contains("secid=106.JPM"))
        .expect("再用反查到的 secid 取快照");
    assert!(
        search_at < snapshot_at,
        "顺序必须是先反查再取快照：{urls:?}"
    );
}

#[tokio::test]
async fn unknown_ticker_without_search_hit_is_not_found() {
    let (provider, _) = snapshots_provider();
    let error = provider
        .snapshots(SnapshotKind::Stocks, &["ZZZZNOTAREAL".to_owned()])
        .await
        .expect_err("未知标的不该返回数据");
    assert!(matches!(error, MarketError::NotFound { .. }), "{error:?}");
}

// ---------------------------------------------------------------- 错误分类

fn failing_provider(response: FakeResponse) -> EastmoneyProvider {
    EastmoneyProvider::with_transport(
        Arc::new(FakeTransport::new(vec![(
            "qt/stock/get".to_owned(),
            response,
        )])),
        config(),
    )
}

#[tokio::test]
async fn http_429_is_rate_limited_with_retry_after() {
    let provider = failing_provider(FakeResponse::status(429, Some(7)));
    let error = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect_err("429 是错误");
    match error {
        MarketError::RateLimited { retry_after_secs } => assert_eq!(retry_after_secs, 7),
        other => panic!("应为 RateLimited，实际 {other:?}"),
    }
}

#[tokio::test]
async fn http_500_is_an_upstream_error() {
    let provider = failing_provider(FakeResponse::status(500, None));
    let error = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect_err("500 是错误");
    match error {
        MarketError::Upstream { status, .. } => assert_eq!(status, Some(500)),
        other => panic!("应为 Upstream，实际 {other:?}"),
    }
}

#[tokio::test]
async fn http_404_is_rejected() {
    let provider = failing_provider(FakeResponse::status(404, None));
    let error = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect_err("404 是错误");
    assert!(
        matches!(error, MarketError::Rejected { status: 404 }),
        "{error:?}"
    );
}

#[tokio::test]
async fn non_json_body_is_invalid() {
    let provider = failing_provider(FakeResponse {
        status: 200,
        body: "<html>not json</html>".to_owned(),
        retry_after_secs: None,
    });
    let error = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect_err("非 JSON 是错误");
    assert!(matches!(error, MarketError::Invalid { .. }), "{error:?}");
}

// ---------------------------------------------------------------- 缓存 / 降级

#[tokio::test]
async fn second_call_hits_the_cache_and_not_upstream() {
    let transport = FakeTransport::new(vec![(
        "qt/stock/get?secid=105.AAPL".to_owned(),
        FakeResponse::ok(&fixture("snapshot_aapl.json")),
    )]);
    let provider = EastmoneyProvider::with_transport(
        Arc::new(transport.clone()),
        EastmoneyConfig {
            snapshot_ttl: Duration::from_secs(60),
            ..config()
        },
    );
    let first = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第一次成功");
    let second = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第二次命中缓存");
    assert_eq!(first["source"], "eastmoney");
    assert_eq!(second["source"], "cache");
    assert_eq!(first["as_of"], second["as_of"]);
    assert_eq!(first["data"], second["data"]);
    assert_eq!(
        transport.count("qt/stock/get?secid=105.AAPL"),
        1,
        "TTL 内只打一次上游"
    );
}

#[tokio::test]
async fn expired_cache_degrades_to_stale_on_upstream_failure() {
    let transport = FakeTransport::new(vec![(
        "qt/stock/get?secid=105.AAPL".to_owned(),
        FakeResponse::ok(&fixture("snapshot_aapl.json")),
    )]);
    let provider = EastmoneyProvider::with_transport(
        Arc::new(transport.clone()),
        EastmoneyConfig {
            snapshot_ttl: Duration::ZERO,
            ..config()
        },
    );
    let fresh = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第一次成功");
    transport.force_status(Some(500));
    let stale = provider
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("上游挂掉时用 stale，而不是报错");
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["source"], "stale_cache");
    assert_eq!(stale["as_of"], fresh["as_of"], "保留原始数据时间");
    assert_eq!(stale["data"], fresh["data"]);
    // 健康度要如实记录失败。
    assert!(provider.health().consecutive_failures >= 1);
}

// ---------------------------------------------------------------- 市场状态

#[tokio::test]
async fn market_status_is_offline_and_time_zone_aware() {
    let (provider, transport) = snapshots_provider();
    let envelope = provider.market_status().await.expect("市场状态");
    assert_envelope(&envelope);
    let data = &envelope;
    let market = data["market"].as_str().expect("market");
    assert!(matches!(market, "open" | "closed"), "{market}");
    assert!(data["afterHours"].is_boolean());
    assert!(data["earlyHours"].is_boolean());
    let server = data["serverTime"].as_str().expect("serverTime");
    assert!(DateTime::parse_from_rfc3339(server).is_ok(), "{server}");
    assert_eq!(data["timezone"], "America/New_York");
    assert_eq!(transport.urls().len(), 0, "市场状态不访问上游");
}

// ---------------------------------------------------------------- bars 协议

fn bars_provider() -> (EastmoneyProvider, FakeTransport) {
    provider(vec![(
        "kline/get?secid=105.AAPL".to_owned(),
        FakeResponse::ok(&fixture("kline_aapl_daily.json")),
    )])
}

#[tokio::test]
async fn bars_returns_the_protocol_series_shape() {
    let (provider, transport) = bars_provider();
    let query = BarsQuery {
        schema: "ohlcv-1d".to_owned(),
        after: None,
        limit: Some(5),
    };
    let envelope = provider.bars("AAPL", &query).await.expect("bars 成功");
    assert_envelope(&envelope);
    let series = &envelope["series"];
    let header = &series["header"];
    assert_eq!(header["ts_unit"], "ms");
    assert_eq!(header["publisher"], "eastmoney");
    assert_eq!(header["price_currency"], "USD");
    assert_eq!(header["display_decimals"], 3);
    assert_eq!(header["schema"], "ohlcv-1d");
    let records = series["records"].as_array().expect("records");
    assert_eq!(records.len(), 5);
    assert!(records[0]["time"].as_i64().unwrap_or(0) > 0);
    assert_eq!(header["watermark"], records[4]["time"]);
    assert_eq!(envelope["page"]["has_more"], false);
    assert!(transport.urls().iter().any(|url| url.contains("klt=101")));
}

#[tokio::test]
async fn bars_after_returns_only_newer_records() {
    let (provider, _) = bars_provider();
    let all = provider
        .bars(
            "AAPL",
            &BarsQuery {
                schema: "ohlcv-1d".to_owned(),
                after: None,
                limit: Some(5),
            },
        )
        .await
        .expect("bars 成功");
    let records = all["series"]["records"].as_array().expect("records");
    let watermark = records[2]["time"].as_i64().expect("第三条时间");
    let delta = provider
        .bars(
            "AAPL",
            &BarsQuery {
                schema: "ohlcv-1d".to_owned(),
                after: Some(watermark),
                limit: Some(5),
            },
        )
        .await
        .expect("增量成功");
    let delta_records = delta["series"]["records"].as_array().expect("records");
    assert_eq!(delta_records.len(), 2);
    for record in delta_records {
        assert!(record["time"].as_i64().unwrap_or(0) > watermark);
    }
}

#[tokio::test]
async fn unsupported_bars_schema_is_invalid_not_panicking() {
    let (provider, _) = bars_provider();
    let error = provider
        .bars(
            "AAPL",
            &BarsQuery {
                schema: "ohlcv-1s".to_owned(),
                after: None,
                limit: None,
            },
        )
        .await
        .expect_err("1s 不支持");
    assert!(matches!(error, MarketError::Invalid { .. }), "{error:?}");
}

// ---------------------------------------------------------------- 名称

#[tokio::test]
async fn names_returns_a_symbol_to_name_map() {
    let transport = FakeTransport::new(vec![(
        "qt/stock/get?secid=105.AAPL".to_owned(),
        FakeResponse::ok(&fixture("snapshot_aapl.json")),
    )]);
    let provider = EastmoneyProvider::with_transport(
        Arc::new(transport),
        EastmoneyConfig {
            names_ttl: Duration::from_secs(60),
            ..config()
        },
    );
    let envelope = provider
        .names(&["AAPL".to_owned()])
        .await
        .expect("名称成功");
    assert_eq!(envelope["names"]["AAPL"], "苹果");
    assert_eq!(envelope["count"], 1);
}

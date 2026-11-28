//! 多源行情链的**离线**集成测试：腾讯 / 新浪 / 东财的响应都是
//! `tests/fixtures/` 里录制的真实响应（2026-11-28），注入的 `FakeTransport`
//! 按 URL 片段回放，一次网络都不打。
//!
//! 覆盖：东财 429 / 403 → 自动切腾讯；熔断打开后跳过该源；全链失败 +
//! 过期缓存 → `stale: true`；全链失败且无缓存 → 错误；批量只打一次上游；
//! 三源归一化一致性；`ROOSTBOT_MARKET_SOURCES` 顺序生效。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_market::{
    BreakerConfig, ChainConfig, HttpResponse, HttpTransport, MarketError, MarketProvider,
    QuoteSourceKind, SnapshotKind, SourceChain,
};
use serde_json::Value;

// ---------------------------------------------------------------- 假传输

#[derive(Debug, Clone)]
struct FakeReply {
    status: u16,
    body: Vec<u8>,
    retry_after_secs: Option<u64>,
}

impl FakeReply {
    fn ok(bytes: &'static [u8]) -> Self {
        Self {
            status: 200,
            body: bytes.to_vec(),
            retry_after_secs: None,
        }
    }

    fn json(fixture: &str) -> Self {
        Self {
            status: 200,
            body: fixture.as_bytes().to_vec(),
            retry_after_secs: None,
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            body: b"{}".to_vec(),
            retry_after_secs: None,
        }
    }
}

#[derive(Debug, Clone)]
struct FakeTransport {
    routes: Vec<(&'static str, FakeReply)>,
    forced_status: Arc<Mutex<Option<u16>>>,
    counts: Arc<Mutex<HashMap<&'static str, usize>>>,
    urls: Arc<Mutex<Vec<String>>>,
}

impl FakeTransport {
    fn new(routes: Vec<(&'static str, FakeReply)>) -> Self {
        Self {
            routes,
            forced_status: Arc::new(Mutex::new(None)),
            counts: Arc::new(Mutex::new(HashMap::new())),
            urls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn force_status(&self, status: Option<u16>) {
        *self.forced_status.lock().expect("forced 锁") = status;
    }

    fn count(&self, needle: &str) -> usize {
        self.counts
            .lock()
            .expect("counts 锁")
            .get(needle)
            .copied()
            .unwrap_or(0)
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().expect("urls 锁").clone()
    }
}

#[async_trait]
impl HttpTransport for FakeTransport {
    async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
        self.urls.lock().expect("urls 锁").push(url.to_owned());
        if let Some(status) = *self.forced_status.lock().expect("forced 锁") {
            return Ok(HttpResponse {
                status,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            });
        }
        for (needle, reply) in &self.routes {
            if url.contains(needle) {
                *self
                    .counts
                    .lock()
                    .expect("counts 锁")
                    .entry(*needle)
                    .or_insert(0) += 1;
                return Ok(HttpResponse {
                    status: reply.status,
                    body: reply.body.clone(),
                    retry_after_secs: reply.retry_after_secs,
                });
            }
        }
        // 没录到的 URL 一律 404：出现它就是用例写漏了。
        Ok(HttpResponse {
            status: 404,
            body: b"{}".to_vec(),
            retry_after_secs: None,
        })
    }
}

// ---------------------------------------------------------------- 夹具

const EASTMONEY_AAPL: &str = include_str!("fixtures/snapshot_aapl_aligned.json");
const EASTMONEY_SPX: &str = include_str!("fixtures/snapshot_spx.json");
const TENCENT_US: &[u8] = include_bytes!("fixtures/tencent_us.txt");
const TENCENT_INDEX: &[u8] = include_bytes!("fixtures/tencent_index.txt");
const SINA_US: &[u8] = include_bytes!("fixtures/sina_us.txt");

const EASTMONEY: &str = "qt/stock/get?secid=105.AAPL";
const EASTMONEY_INDEX: &str = "qt/stock/get?secid=100.SPX";
const TENCENT: &str = "qt.gtimg.cn/q=";
const SINA: &str = "hq.sinajs.cn/list=";

fn eastmoney_routes() -> Vec<(&'static str, FakeReply)> {
    vec![
        (EASTMONEY, FakeReply::json(EASTMONEY_AAPL)),
        (EASTMONEY_INDEX, FakeReply::json(EASTMONEY_SPX)),
        (TENCENT, FakeReply::ok(TENCENT_US)),
        (SINA, FakeReply::ok(SINA_US)),
    ]
}

fn chain(
    routes: Vec<(&'static str, FakeReply)>,
    order: Vec<QuoteSourceKind>,
    snapshot_ttl: Duration,
) -> (SourceChain, Arc<FakeTransport>) {
    let transport = Arc::new(FakeTransport::new(routes));
    let config = ChainConfig {
        order,
        breaker: BreakerConfig::default(),
        breaker_overrides: Vec::new(),
        snapshot_ttl,
        cache_capacity: 64,
    };
    let chain = SourceChain::with_transport(transport.clone(), config);
    (chain, transport)
}

fn all_sources() -> Vec<QuoteSourceKind> {
    vec![
        QuoteSourceKind::Eastmoney,
        QuoteSourceKind::Tencent,
        QuoteSourceKind::Sina,
    ]
}

fn row(envelope: &Value, index: usize) -> &Value {
    &envelope["snapshots"][index]
}

fn approx(value: &Value, expected: f64) {
    let actual = value
        .as_f64()
        .unwrap_or_else(|| panic!("不是数字：{value}"));
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}

// ---------------------------------------------------------------- 用例

/// 东财 429（限流）→ 自动用腾讯，响应 `source = "tencent"`，东财只被打一次。
#[tokio::test]
async fn eastmoney_rate_limit_falls_back_to_tencent() {
    let (chain, transport) = chain(
        vec![
            (EASTMONEY, FakeReply::status(429)),
            (TENCENT, FakeReply::ok(TENCENT_US)),
            (SINA, FakeReply::ok(SINA_US)),
        ],
        all_sources(),
        Duration::from_secs(5),
    );
    let envelope = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("东财限流后应回退到腾讯");
    assert_eq!(envelope["source"], "tencent");
    assert_eq!(envelope["stale"], false);
    assert_eq!(envelope["count"], 1);
    assert_eq!(row(&envelope, 0)["symbol"], "AAPL");
    assert_eq!(row(&envelope, 0)["source"], "tencent");
    approx(&row(&envelope, 0)["price"], 358.54);
    assert_eq!(
        transport.urls().len(),
        2,
        "东财一次 + 腾讯一次，不该再打新浪: {:?}",
        transport.urls()
    );
    assert_eq!(transport.count(EASTMONEY), 1);
    assert_eq!(transport.count(TENCENT), 1);
    assert_eq!(transport.count(SINA), 0);

    let sources = chain.sources();
    assert_eq!(sources[0].state, "open", "429 立即打开东财熔断");
    assert_eq!(sources[0].opens, 1);
    assert_eq!(sources[1].state, "closed");
    assert_eq!(
        chain.health().upstream(),
        "degraded",
        "在用备源时状态必须是 degraded"
    );
    assert_eq!(chain.health().sources.len(), 3);
}

/// 403（被封禁）也立即打开熔断，并且响应里带真实来源。
#[tokio::test]
async fn eastmoney_forbidden_falls_back_and_opens_the_breaker() {
    let (chain, transport) = chain(
        vec![
            (EASTMONEY, FakeReply::status(403)),
            (TENCENT, FakeReply::ok(TENCENT_US)),
        ],
        all_sources(),
        Duration::from_secs(5),
    );
    let envelope = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("403 后回退");
    assert_eq!(envelope["source"], "tencent");
    let health = chain.sources();
    assert_eq!(health[0].state, "open");
    assert_eq!(health[0].last_status, Some(403));
    assert_eq!(transport.count(EASTMONEY), 1);
}

/// 熔断打开后，下一次请求直接跳过它，不再打上游。
#[tokio::test]
async fn open_breaker_is_skipped_on_the_next_call() {
    let (chain, transport) = chain(
        vec![
            (EASTMONEY, FakeReply::status(429)),
            (TENCENT, FakeReply::ok(TENCENT_US)),
        ],
        all_sources(),
        Duration::ZERO,
    );
    for _ in 0..2 {
        let envelope = chain
            .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
            .await
            .expect("腾讯在服务");
        assert_eq!(envelope["source"], "tencent");
    }
    assert_eq!(
        transport.count(EASTMONEY),
        1,
        "第二次请求必须跳过已熔断的东财"
    );
    assert_eq!(transport.count(TENCENT), 2);
    let health = chain.sources();
    assert_eq!(health[0].requests, 1, "被跳过不算 requests");
    assert!(health[0].skips >= 1, "跳过的次数要记下来");
}

/// 全链失败且没有缓存 → 错误（API 层翻 502），不是空数组。
#[tokio::test]
async fn all_sources_failing_without_cache_is_an_error() {
    let (chain, transport) = chain(vec![], all_sources(), Duration::ZERO);
    transport.force_status(Some(500));
    let error = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect_err("没有任何源能出数");
    assert!(
        matches!(
            error,
            MarketError::Upstream {
                status: Some(500),
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(transport.urls().len(), 3, "三个源各试一次，然后如实失败");
}

/// 全链失败但有过期缓存 → 200 + `stale: true` + `source: "stale_cache"`，
/// `as_of` 保持旧数据的时间。
#[tokio::test]
async fn all_sources_failing_with_stale_cache_returns_stale() {
    let (chain, transport) = chain(
        vec![(TENCENT, FakeReply::ok(TENCENT_US))],
        vec![QuoteSourceKind::Tencent],
        Duration::ZERO,
    );
    let fresh = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第一次成功");
    let as_of = fresh["as_of"].clone();
    assert_eq!(fresh["source"], "tencent");

    transport.force_status(Some(503));
    let stale = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("有过期缓存就降级，不报错");
    assert_eq!(stale["source"], "stale_cache");
    assert_eq!(stale["stale"], true);
    assert_eq!(stale["as_of"], as_of, "stale 必须保留原始时间");
    approx(&row(&stale, 0)["price"], 358.54);
}

/// 批量：一次请求多个标的，上游只打一次（腾讯一条 URL 带回两行）。
#[tokio::test]
async fn batch_quotes_hit_the_upstream_once() {
    let (chain, transport) = chain(
        vec![(TENCENT, FakeReply::ok(TENCENT_US))],
        vec![QuoteSourceKind::Tencent],
        Duration::from_secs(5),
    );
    let envelope = chain
        .snapshots(
            SnapshotKind::Stocks,
            &["AAPL".to_owned(), "MSFT".to_owned()],
        )
        .await
        .expect("批量成功");
    assert_eq!(envelope["count"], 2);
    assert_eq!(row(&envelope, 0)["symbol"], "AAPL");
    assert_eq!(row(&envelope, 1)["symbol"], "MSFT");
    assert_eq!(transport.urls().len(), 1, "批量只允许一次上游请求");
    let url = &transport.urls()[0];
    assert!(url.contains("usAAPL,usMSFT"), "{url}");
}

/// `ROOSTBOT_MARKET_SOURCES` 的顺序生效：新浪排第一就不打东财。
#[tokio::test]
async fn configured_order_is_honored() {
    let (chain, transport) = chain(
        eastmoney_routes(),
        vec![QuoteSourceKind::Sina, QuoteSourceKind::Eastmoney],
        Duration::from_secs(5),
    );
    let envelope = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("新浪成功");
    assert_eq!(envelope["source"], "sina");
    assert_eq!(
        transport.count(EASTMONEY),
        0,
        "排第一的源成功就不该再打东财"
    );
}

/// 同一标的三个源归一化后的核心字段一致（三份 fixture 是同一时刻录的）。
#[tokio::test]
async fn three_sources_normalize_to_the_same_core_fields() {
    let cases: Vec<(QuoteSourceKind, Vec<(&'static str, FakeReply)>)> = vec![
        (
            QuoteSourceKind::Eastmoney,
            vec![(EASTMONEY, FakeReply::json(EASTMONEY_AAPL))],
        ),
        (
            QuoteSourceKind::Tencent,
            vec![(TENCENT, FakeReply::ok(TENCENT_US))],
        ),
        (QuoteSourceKind::Sina, vec![(SINA, FakeReply::ok(SINA_US))]),
    ];
    for (source, routes) in cases {
        let (chain, _) = chain(routes, vec![source], Duration::from_secs(5));
        let envelope = chain
            .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
            .await
            .unwrap_or_else(|err| panic!("{source} 应该成功：{err}"));
        assert_eq!(envelope["source"], source.as_str());
        let row = row(&envelope, 0);
        approx(&row["price"], 358.54);
        approx(&row["change"], 2.96);
        approx(&row["change_percent"], 0.83);
        assert_eq!(row["currency"], "USD", "{source}");
        assert_eq!(row["asset_class"], "equity", "{source}");
        assert_eq!(row["source"], source.as_str());
        assert!(
            row["as_of_iso"]
                .as_str()
                .is_some_and(|iso| iso.contains("-05:00") || iso.contains("-04:00")),
            "{source} 的 as_of_iso 必须带美东时区：{row}"
        );
    }
}

/// 指数的报价（`SnapshotKind::Indexes`）也走备源，`asset_class = "index"`。
#[tokio::test]
async fn index_quotes_fall_back_to_tencent() {
    let (chain, transport) = chain(
        vec![
            (EASTMONEY_INDEX, FakeReply::status(429)),
            (TENCENT, FakeReply::ok(TENCENT_INDEX)),
        ],
        all_sources(),
        Duration::from_secs(5),
    );
    let envelope = chain
        .snapshots(SnapshotKind::Indexes, &["GSPC".to_owned()])
        .await
        .expect("指数回退");
    assert_eq!(envelope["source"], "tencent");
    let row = row(&envelope, 0);
    assert_eq!(row["symbol"], "GSPC");
    assert_eq!(row["asset_class"], "index");
    assert_eq!(row["currency"], "USD");
    approx(&row["price"], 7297.49);
    assert_eq!(transport.count(EASTMONEY_INDEX), 1);
}

/// 缓存命中的语义不变：第二次同一请求 `source: "cache"` 且不打上游。
#[tokio::test]
async fn fresh_cache_returns_source_cache_without_hitting_a_source() {
    let (chain, transport) = chain(
        vec![(TENCENT, FakeReply::ok(TENCENT_US))],
        vec![QuoteSourceKind::Tencent],
        Duration::from_secs(60),
    );
    let first = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第一次成功");
    let second = chain
        .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
        .await
        .expect("第二次命中缓存");
    assert_eq!(first["source"], "tencent");
    assert_eq!(second["source"], "cache");
    assert_eq!(second["as_of"], first["as_of"]);
    assert_eq!(second["snapshots"], first["snapshots"]);
    assert_eq!(transport.urls().len(), 1);
}

/// 空 symbols 是参数错误，不打任何上游。
#[tokio::test]
async fn empty_symbols_is_invalid_without_touching_upstream() {
    let (chain, transport) = chain(eastmoney_routes(), all_sources(), Duration::from_secs(5));
    let error = chain
        .snapshots(SnapshotKind::Stocks, &[])
        .await
        .expect_err("空请求必须报错");
    assert!(matches!(error, MarketError::Invalid { .. }), "{error:?}");
    assert!(transport.urls().is_empty());
}

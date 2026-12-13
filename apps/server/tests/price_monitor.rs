//! 价格触发监控（B 批）测试：全部离网（假上游 + 内存候选 / 触发入口）。
//!
//! 覆盖验收点：
//! - `price_above` / `price_below` 命中与不命中；
//! - `pct_change_above` / `pct_change_below` 的 `previous_close` 与 `day_open` 两种参考价；
//! - 参考价缺失只跳过本条，不 panic；
//! - `one_shot` 只触发一次；`recurring` 冷却窗口内不触发、窗口外触发；
//! - 同一个 tick 内多条股票自动化只打一次上游（用计数断言）；
//! - 上游未配置 → `skipped = "unconfigured"`，不读库、不打上游、不报错；
//! - 非法 `trigger_config` 跳过并记 warn，不影响同一 tick 的其他条；
//! - 触发调用的参数是 `(id, None, false)`（tick 不预排执行记录、不是手动触发；
//!   执行记录由 `execute_fire` 在起回合前补上）；
//! - 同一 tick 内同一自动化只触发一次（多条条件同时命中）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, routing::get};
use chrono::{DateTime, Duration, Utc};
use roostbot_api::AppState;
use roostbot_api::price_monitor::{
    PriceCandidate, PriceFire, PriceMonitorStore, SkipReason, TickSummary, tick, tick_with,
};
use roostbot_core::{Env, Settings};
use serde_json::{Value, json};
use uuid::Uuid;

// ------------------------------------------------------------ 假上游

#[derive(Debug, Clone, Copy)]
struct FakeQuote {
    price: f64,
    previous_close: Option<f64>,
    open: Option<f64>,
}

fn q(price: f64, previous_close: Option<f64>, open: Option<f64>) -> FakeQuote {
    FakeQuote {
        price,
        previous_close,
        open,
    }
}

#[derive(Clone)]
struct FakeMarket {
    quotes: Arc<HashMap<String, FakeQuote>>,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    fail: Arc<Mutex<bool>>,
}

struct FakeUpstream {
    base_url: String,
    market: FakeMarket,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeUpstream {
    async fn spawn(quotes: HashMap<String, FakeQuote>) -> Self {
        let market = FakeMarket {
            quotes: Arc::new(quotes),
            hits: Arc::new(AtomicUsize::new(0)),
            requests: Arc::new(Mutex::new(Vec::new())),
            fail: Arc::new(Mutex::new(false)),
        };
        let app = Router::new()
            .route("/api/v1/market-data/snapshots/stocks", get(snapshots))
            .route("/api/v1/market-data/snapshots/indexes", get(snapshots))
            .with_state(market.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定假上游端口");
        let addr = listener.local_addr().expect("读取假上游地址");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("假上游启动");
        });
        Self {
            base_url: format!("http://{addr}"),
            market,
            task,
        }
    }

    fn hits(&self) -> usize {
        self.market.hits.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<String> {
        self.market.requests.lock().expect("请求记录锁").clone()
    }

    fn set_failing(&self, failing: bool) {
        *self.market.fail.lock().expect("上游行为锁") = failing;
    }
}

/// 批量快照：只返回被请求且本地有报价的 symbol，形状与代理层透传的上游一致。
async fn snapshots(
    State(market): State<FakeMarket>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    market.hits.fetch_add(1, Ordering::SeqCst);
    market.requests.lock().expect("请求记录锁").push(format!(
        "{}?symbols={}",
        uri.path(),
        query.get("symbols").cloned().unwrap_or_default()
    ));
    if *market.fail.lock().expect("上游行为锁") {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": "boom" })),
        )
            .into_response();
    }
    let rows: Vec<Value> = query
        .get("symbols")
        .map(|symbols| {
            symbols
                .split(',')
                .map(str::trim)
                .filter(|symbol| !symbol.is_empty())
                .filter_map(|symbol| {
                    let quote = market.quotes.get(&symbol.to_uppercase())?;
                    Some(json!({
                        "symbol": symbol,
                        "price": quote.price,
                        "previous_close": quote.previous_close,
                        "open": quote.open,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    Json(json!({ "as_of": "2026-11-28T00:00:00Z", "snapshots": rows })).into_response()
}

// ------------------------------------------------------------ 假存储 / 假触发

#[derive(Debug, Default)]
struct FakeStore {
    candidates: Mutex<Vec<PriceCandidate>>,
    /// 模拟 `metadata.price_monitor.last_trigger_at`。
    last: Mutex<HashMap<Uuid, DateTime<Utc>>>,
    claims: Mutex<Vec<Claim>>,
    reads: AtomicUsize,
}

#[derive(Debug, Clone)]
struct Claim {
    automation_id: Uuid,
    price: f64,
}

impl FakeStore {
    fn with(candidates: Vec<PriceCandidate>) -> Self {
        Self {
            candidates: Mutex::new(candidates),
            ..Self::default()
        }
    }

    fn claims(&self) -> Vec<Claim> {
        self.claims.lock().expect("认领记录锁").clone()
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PriceMonitorStore for FakeStore {
    async fn candidates(&self) -> Result<Vec<PriceCandidate>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let candidates = self.candidates.lock().expect("候选锁").clone();
        let mut last = self.last.lock().expect("触发时间锁");
        for candidate in &candidates {
            if let Some(at) = candidate.last_trigger_at {
                last.entry(candidate.id).or_insert(at);
            }
        }
        Ok(candidates
            .into_iter()
            .map(|mut candidate| {
                candidate.last_trigger_at = last
                    .get(&candidate.id)
                    .copied()
                    .or(candidate.last_trigger_at);
                candidate
            })
            .collect())
    }

    async fn claim(
        &self,
        id: Uuid,
        expected: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
        price: f64,
    ) -> Result<bool, String> {
        let mut last = self.last.lock().expect("触发时间锁");
        if last.get(&id).copied() != expected {
            return Ok(false);
        }
        last.insert(id, at);
        self.claims.lock().expect("认领记录锁").push(Claim {
            automation_id: id,
            price,
        });
        Ok(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FireCall {
    automation_id: Uuid,
    execution_id: Option<Uuid>,
    manual: bool,
}

#[derive(Debug)]
struct FakeFire {
    calls: Mutex<Vec<FireCall>>,
    success: bool,
}

impl Default for FakeFire {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            success: true,
        }
    }
}

impl FakeFire {
    fn calls(&self) -> Vec<FireCall> {
        self.calls.lock().expect("触发记录锁").clone()
    }
}

#[async_trait]
impl PriceFire for FakeFire {
    async fn fire(
        &self,
        _state: &AppState,
        automation_id: Uuid,
        execution_id: Option<Uuid>,
        manual: bool,
    ) -> Result<bool, String> {
        self.calls.lock().expect("触发记录锁").push(FireCall {
            automation_id,
            execution_id,
            manual,
        });
        Ok(self.success)
    }
}

// ------------------------------------------------------------ 夹具

fn test_settings(base_url: Option<&str>) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: base_url.map(str::to_owned),
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join("roostbot-price-monitor-tests"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

struct Harness {
    upstream: FakeUpstream,
    store: Arc<FakeStore>,
    fire: Arc<FakeFire>,
    state: AppState,
}

impl Harness {
    async fn new(quotes: &[(&str, FakeQuote)], candidates: Vec<PriceCandidate>) -> Self {
        let quotes: HashMap<String, FakeQuote> = quotes
            .iter()
            .map(|(symbol, quote)| ((*symbol).to_owned(), *quote))
            .collect();
        let upstream = FakeUpstream::spawn(quotes).await;
        let state = AppState::new(test_settings(Some(&upstream.base_url)), None);
        let store = Arc::new(FakeStore::with(candidates));
        let fire = Arc::new(FakeFire::default());
        Self {
            upstream,
            store,
            fire,
            state,
        }
    }

    async fn tick(&self) -> TickSummary {
        tick_with(&self.state, self.store.as_ref(), self.fire.as_ref())
            .await
            .expect("tick 不应返回 Err")
    }

    fn calls(&self) -> Vec<FireCall> {
        self.fire.calls()
    }

    fn hits(&self) -> usize {
        self.upstream.hits()
    }

    fn requests(&self) -> Vec<String> {
        self.upstream.requests()
    }
}

fn candidate(id: Uuid, config: Value, last_trigger_at: Option<DateTime<Utc>>) -> PriceCandidate {
    PriceCandidate {
        id,
        name: format!("auto-{id}"),
        config,
        last_trigger_at,
    }
}

#[allow(clippy::needless_pass_by_value)] // 测试里就地传 `json!` 表达式，读起来更直接
fn config(
    symbol: &str,
    market: &str,
    conditions: Value,
    mode: &str,
    cooldown_seconds: Option<i64>,
) -> Value {
    let retrigger = match cooldown_seconds {
        Some(seconds) => json!({ "mode": mode, "cooldown_seconds": seconds }),
        None => json!({ "mode": mode }),
    };
    json!({
        "symbol": symbol,
        "market": market,
        "conditions": conditions,
        "retrigger": retrigger,
    })
}

fn price_above(value: f64) -> Value {
    json!([{ "type": "price_above", "value": value }])
}

fn price_below(value: f64) -> Value {
    json!([{ "type": "price_below", "value": value }])
}

fn pct(kind: &str, value: f64, reference: &str) -> Value {
    json!([{ "type": kind, "value": value, "reference": reference }])
}

// ------------------------------------------------------------ 1. 绝对价格

#[tokio::test]
async fn price_above_hit_triggers_once() {
    let id = Uuid::now_v7();
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            id,
            config("NVDA", "stock", price_above(100.0), "one_shot", None),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.candidates, 1);
    assert_eq!(summary.evaluated, 1);
    assert_eq!(summary.triggered, 1, "150 > 100 必须触发");
    assert_eq!(summary.skipped, None);

    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0],
        FireCall {
            automation_id: id,
            execution_id: None,
            manual: false,
        },
        "价格触发必须走 (id, None, false)"
    );
    assert_eq!(harness.store.claims().len(), 1);
    assert_eq!(harness.store.claims()[0].automation_id, id);
    assert!((harness.store.claims()[0].price - 150.0).abs() < 1e-9);
}

#[tokio::test]
async fn price_above_miss_does_not_trigger() {
    let harness = Harness::new(
        &[("NVDA", q(90.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_above(100.0), "one_shot", None),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 0);
    assert!(harness.calls().is_empty());
    assert!(harness.store.claims().is_empty(), "不命中不得写触发时间");
}

#[tokio::test]
async fn price_below_hit_triggers() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_below(200.0), "one_shot", None),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 1, "150 < 200 必须触发");
}

// ------------------------------------------------------------ 2. 涨跌幅

#[tokio::test]
async fn pct_change_above_uses_previous_close() {
    // 150 vs 昨收 100 = +50%，阈值 5% → 命中。
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config(
                "NVDA",
                "stock",
                pct("pct_change_above", 5.0, "previous_close"),
                "one_shot",
                None,
            ),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 1);
}

#[tokio::test]
async fn pct_change_below_uses_day_open() {
    // 90 vs 今开 100 = -10%，阈值 5%（跌超 5%）→ 命中。
    let harness = Harness::new(
        &[("NVDA", q(90.0, Some(95.0), Some(100.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config(
                "NVDA",
                "stock",
                pct("pct_change_below", 5.0, "day_open"),
                "one_shot",
                None,
            ),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 1, "相对今开跌 10% 超过 5% 阈值");
}

#[tokio::test]
async fn pct_change_missing_reference_is_skipped() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, None, None))],
        vec![candidate(
            Uuid::now_v7(),
            config(
                "NVDA",
                "stock",
                pct("pct_change_above", 5.0, "previous_close"),
                "one_shot",
                None,
            ),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.missing_reference, 1);
    assert_eq!(summary.triggered, 0);
    assert!(harness.calls().is_empty());
}

// ------------------------------------------------------------ 3. 去重与冷却

#[tokio::test]
async fn one_shot_fires_only_once() {
    let id = Uuid::now_v7();
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            id,
            config("NVDA", "stock", price_above(100.0), "one_shot", None),
            None,
        )],
    )
    .await;

    assert_eq!(harness.tick().await.triggered, 1);
    let second = harness.tick().await;
    assert_eq!(second.triggered, 0, "one_shot 触发过就不再触发");
    assert_eq!(second.claim_skipped, 0, "冷却判断在读库阶段就短路了");
    assert_eq!(harness.calls().len(), 1);
    assert_eq!(harness.store.claims().len(), 1);
}

#[tokio::test]
async fn recurring_inside_cooldown_does_not_fire() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_above(100.0), "recurring", Some(3600)),
            Some(Utc::now() - Duration::seconds(60)),
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 0, "60 秒前刚触发过，冷却 1 小时");
    assert!(harness.calls().is_empty());
    assert!(harness.store.claims().is_empty());
}

#[tokio::test]
async fn recurring_after_cooldown_fires() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_above(100.0), "recurring", Some(3600)),
            Some(Utc::now() - Duration::seconds(7200)),
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 1, "2 小时前触发过，冷却 1 小时已过");
}

#[tokio::test]
async fn recurring_default_cooldown_is_one_hour() {
    // 不写 cooldown_seconds → 默认 3600 秒；1 小时前刚触发过、余额不足 → 不触发。
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_above(100.0), "recurring", None),
            Some(Utc::now() - Duration::seconds(3599)),
        )],
    )
    .await;

    assert_eq!(harness.tick().await.triggered, 0);
}

// ------------------------------------------------------------ 4. 批量行情

#[tokio::test]
async fn many_automations_share_one_snapshot_request() {
    let harness = Harness::new(
        &[
            ("NVDA", q(150.0, Some(100.0), Some(120.0))),
            ("AMD", q(250.0, Some(100.0), Some(120.0))),
            ("TSLA", q(350.0, Some(100.0), Some(120.0))),
        ],
        vec![
            candidate(
                Uuid::now_v7(),
                config("NVDA", "stock", price_above(100.0), "one_shot", None),
                None,
            ),
            candidate(
                Uuid::now_v7(),
                config("AMD", "stock", price_above(100.0), "one_shot", None),
                None,
            ),
            candidate(
                Uuid::now_v7(),
                config("TSLA", "stock", price_above(100.0), "one_shot", None),
                None,
            ),
        ],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 3);
    assert_eq!(harness.hits(), 1, "三条股票自动化只打一次上游");
    let requests = harness.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains("NVDA") && requests[0].contains("AMD") && requests[0].contains("TSLA"),
        "一次请求要带齐所有标的: {requests:?}"
    );
}

#[tokio::test]
async fn index_automations_use_index_endpoint() {
    let harness = Harness::new(
        &[("GSPC", q(5000.0, Some(4900.0), Some(4950.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("^GSPC", "index", price_above(4000.0), "one_shot", None),
            None,
        )],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.triggered, 1);
    let requests = harness.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].starts_with("/api/v1/market-data/snapshots/indexes"),
        "指数要走 indexes 端点: {requests:?}"
    );
    assert!(
        !requests[0].contains("^GSPC"),
        "指数 symbol 要去前导 ^: {requests:?}"
    );
}

// ------------------------------------------------------------ 5. 上游 / 存储边界

#[tokio::test]
async fn unconfigured_upstream_skips_without_touching_store() {
    let state = AppState::new(test_settings(None), None);
    let store = Arc::new(FakeStore::default());
    let fire = Arc::new(FakeFire::default());

    let summary = tick_with(&state, store.as_ref(), fire.as_ref())
        .await
        .expect("未配置上游不是错误");
    assert_eq!(summary.skipped, Some(SkipReason::Unconfigured));
    assert_eq!(
        serde_json::to_value(&summary).expect("摘要可序列化")["skipped"],
        "unconfigured"
    );
    assert_eq!(store.reads(), 0, "未配置时不该读库");
    assert!(fire.calls().is_empty());

    // `tick` 本身也不 panic（没有数据库、没有上游）。
    let summary = tick(&state).await.expect("tick 不应返回 Err");
    assert_eq!(summary.skipped, Some(SkipReason::Unconfigured));
}

#[tokio::test]
async fn no_database_therefore_no_candidates() {
    let upstream = FakeUpstream::spawn(HashMap::new()).await;
    let state = AppState::new(test_settings(Some(&upstream.base_url)), None);
    // 走生产入口：`PgPriceMonitorStore` 拿不到连接池，应返回空候选而不是报错。
    let summary = tick(&state).await.expect("没有数据库不是错误");
    assert_eq!(summary.skipped, Some(SkipReason::NoCandidates));
    assert_eq!(summary.candidates, 0);
}

#[tokio::test]
async fn upstream_failure_is_reported_as_skipped() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![candidate(
            Uuid::now_v7(),
            config("NVDA", "stock", price_above(100.0), "one_shot", None),
            None,
        )],
    )
    .await;
    harness.upstream.set_failing(true);

    let summary = harness.tick().await;
    assert_eq!(summary.skipped, Some(SkipReason::UpstreamUnavailable));
    assert_eq!(summary.triggered, 0);
    assert!(harness.calls().is_empty());
    assert!(harness.store.claims().is_empty());
}

// ------------------------------------------------------------ 6. 配置非法

#[tokio::test]
async fn invalid_config_is_skipped_and_others_still_run() {
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![
            candidate(
                Uuid::now_v7(),
                json!({ "market": "stock", "conditions": price_above(100.0) }),
                None,
            ),
            candidate(
                Uuid::now_v7(),
                json!({ "symbol": "NVDA", "market": "stock", "conditions": [] }),
                None,
            ),
            candidate(
                Uuid::now_v7(),
                json!({ "symbol": "NVDA", "market": "stock", "conditions": "not-an-array" }),
                None,
            ),
            candidate(
                Uuid::now_v7(),
                config("NVDA", "stock", price_above(100.0), "one_shot", None),
                None,
            ),
        ],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.invalid, 3, "缺 symbol / 空条件 / 形状非法各记一条");
    assert_eq!(summary.triggered, 1, "非法配置不影响同 tick 的合法自动化");
    assert_eq!(harness.calls().len(), 1);
}

// ------------------------------------------------------------ 7. 一次 tick 一次触发

#[tokio::test]
async fn multiple_conditions_fire_once_per_tick() {
    let id = Uuid::now_v7();
    let harness = Harness::new(
        &[("NVDA", q(150.0, Some(100.0), Some(120.0)))],
        vec![
            // 同一 id 的重复行（防一手存储层重复）：一个 tick 内只评估 / 触发一次。
            candidate(
                id,
                config(
                    "NVDA",
                    "stock",
                    json!([
                        { "type": "price_above", "value": 100.0 },
                        { "type": "price_below", "value": 200.0 },
                    ]),
                    "one_shot",
                    None,
                ),
                None,
            ),
            candidate(
                id,
                config(
                    "NVDA",
                    "stock",
                    json!([
                        { "type": "price_above", "value": 100.0 },
                        { "type": "price_below", "value": 200.0 },
                    ]),
                    "one_shot",
                    None,
                ),
                None,
            ),
        ],
    )
    .await;

    let summary = harness.tick().await;
    assert_eq!(summary.candidates, 2);
    assert_eq!(summary.triggered, 1, "多个条件同时命中只触发一次");
    assert_eq!(harness.calls().len(), 1);
    assert_eq!(harness.store.claims().len(), 1);
}

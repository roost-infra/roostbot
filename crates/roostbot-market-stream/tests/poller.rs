//! 离网测试：poller 去重（同 symbol 多 watcher 只打一次上游）、空兴趣不联网、
//! Redis 不可达时快速失败。
//!
//! 这些用例不碰真 Redis / 真上游；WS 帧顺序与连接生命周期的用例在
//! `roostbot-api` 的路由测试里（用内存后端 + 真 WebSocket 握手）。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_market::{
    BarsQuery, InstrumentKind, MarketError, MarketProvider, ProviderHealth, SnapshotKind,
};
use roostbot_market_stream::{MarketStream, RedisBackend, StreamConfig, StreamError};
use serde_json::{Value, json};

/// 记录每次 `snapshots` 调用的 symbol 集合，其余能力一律 Unavailable。
#[derive(Debug, Default)]
struct CountingProvider {
    calls: AtomicUsize,
    requested: Mutex<Vec<Vec<String>>>,
    price: Mutex<f64>,
}

impl CountingProvider {
    fn set_price(&self, price: f64) {
        *self.price.lock().expect("测试价格锁未被毒化") = price;
    }
}

#[async_trait]
impl MarketProvider for CountingProvider {
    async fn market_status(&self) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn snapshots(
        &self,
        _kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, MarketError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requested
            .lock()
            .expect("测试请求锁未被毒化")
            .push(symbols.to_vec());
        let price = *self.price.lock().expect("测试价格锁未被毒化");
        let rows: Vec<Value> = symbols
            .iter()
            .map(|symbol| {
                json!({
                    "symbol": symbol,
                    "price": price,
                    "change": 0.5,
                    "change_percent": 0.26,
                    "previous_close": price - 0.5,
                    "open": price - 1.0,
                    "high": price + 1.0,
                    "low": price - 2.0,
                    "volume": 100,
                    "source": "fake",
                    "as_of": 1_700_000_000_000i64,
                })
            })
            .collect();
        Ok(json!({
            "as_of": "2026-01-01T00:00:00Z",
            "snapshots": rows,
            "count": symbols.len(),
        }))
    }

    async fn intraday(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _interval: &str,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn daily(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _days: u32,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn bars(&self, _instrument: &str, _query: &BarsQuery) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn details(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _limit: u32,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn daily_range(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn names(&self, _symbols: &[String]) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    fn health(&self) -> ProviderHealth {
        ProviderHealth::default()
    }

    async fn overview(&self, _kind: InstrumentKind, _symbol: &str) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn analyst_data(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }

    async fn earnings_calendar(
        &self,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, MarketError> {
        Err(unavailable())
    }
}

fn unavailable() -> MarketError {
    MarketError::Unavailable {
        code: "test_unavailable",
        message: "测试 provider 不提供该能力".to_owned(),
    }
}

fn config() -> StreamConfig {
    StreamConfig {
        shards: 1,
        first_snapshot_wait: std::time::Duration::from_millis(10),
        ..StreamConfig::default()
    }
}

#[tokio::test]
async fn one_upstream_call_per_symbol_set_no_matter_how_many_watchers() {
    let provider = Arc::new(CountingProvider::default());
    let service = MarketStream::memory_with_provider(provider.clone(), config());
    // 同一 symbol 两个 watcher（两个组件 / 两条连接）+ 另一个 symbol。
    service
        .subscribe_symbols(&["AAPL".to_owned(), "aapl".to_owned(), "MSFT".to_owned()])
        .await
        .unwrap();

    let ticks = service.poll_shard(0).await.unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1, "一轮只打一次上游");
    let requested = provider.requested.lock().unwrap().clone();
    assert_eq!(requested, vec![vec!["AAPL".to_owned(), "MSFT".to_owned()]]);
    assert_eq!(ticks.len(), 2, "两个 symbol 各一条 tick");
    assert_eq!(ticks[0].seq + 1, ticks[1].seq, "seq 同 shard 连续");

    // 首帧快照已写入。
    let snapshots = service
        .first_snapshot(&["AAPL".to_owned(), "MSFT".to_owned()])
        .await
        .unwrap();
    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.iter().all(|row| row.price.is_some()));
    assert_eq!(snapshots[0].change_pct, Some(0.26));
}

#[tokio::test]
async fn empty_interest_never_touches_the_upstream() {
    let provider = Arc::new(CountingProvider::default());
    let service = MarketStream::memory_with_provider(provider.clone(), config());
    assert!(service.poll_shard(0).await.unwrap().is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    // 最后一个 watcher 退订后仍在 30s 宽限期内：继续轮询（有数据可推）。
    service
        .subscribe_symbols(&["AAPL".to_owned()])
        .await
        .unwrap();
    service.poll_shard(0).await.unwrap();
    service
        .unsubscribe_symbols(&["AAPL".to_owned()])
        .await
        .unwrap();
    let ticks = service.poll_shard(0).await.unwrap();
    assert_eq!(ticks.len(), 1, "宽限期内 symbol 还没清，仍可推最后一轮");
}

#[tokio::test]
async fn tick_prices_follow_the_upstream_snapshot() {
    let provider = Arc::new(CountingProvider::default());
    let service = MarketStream::memory_with_provider(provider.clone(), config());
    service
        .subscribe_symbols(&["AAPL".to_owned()])
        .await
        .unwrap();

    provider.set_price(190.0);
    let first = service.poll_shard(0).await.unwrap();
    assert!((first[0].price - 190.0).abs() < f64::EPSILON);

    provider.set_price(191.5);
    let second = service.poll_shard(0).await.unwrap();
    assert!((second[0].price - 191.5).abs() < f64::EPSILON);
    assert!(second[0].seq > first[0].seq, "seq 单调");
    assert_eq!(second[0].previous_close, Some(191.0));
}

#[tokio::test]
async fn first_snapshot_fills_missing_symbols_with_placeholders() {
    let service = MarketStream::memory(config());
    let rows = service
        .first_snapshot(&["AAPL".to_owned(), "MSFT".to_owned()])
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.price.is_none()));
    assert_eq!(rows[0].market, "us");
}

#[tokio::test]
async fn redis_connect_fails_fast_instead_of_hanging() {
    let started = std::time::Instant::now();
    let error = RedisBackend::connect("redis://127.0.0.1:1", &config())
        .await
        .expect_err("127.0.0.1:1 不会有 Redis");
    assert!(matches!(
        error,
        StreamError::Redis(_) | StreamError::Unavailable(_)
    ));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "连接失败必须快速返回（实际 {:?}）",
        started.elapsed()
    );
}

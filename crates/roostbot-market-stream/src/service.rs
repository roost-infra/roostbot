//! 推送服务：兴趣注册、单写者 poller、首帧快照、节点内 tick 扇出。
//!
//! 一个 [`MarketStream`] 实例 = 一个 API 节点。节点内：
//!
//! - `N = shards` 个 poller 任务，每个只在自己持有 `md:poller:lease:{shard}`
//!   时打上游；租约到期由下一次 poll 续，进程挂了最多丢一个 TTL。
//! - 一条 Redis Pub/Sub 接收任务（[`RedisBackend`] 内部）把 `md:tick:*` 写进
//!   节点内 `broadcast` 通道，WS 连接各自订阅、按 symbol 过滤。
//!
//! 多实例语义：兴趣计数是**全局**的（Redis Hash），poller 是**单写者**的
//! （租约），tick 是**节点内再扇出**的（Pub/Sub 一次投递到所有节点）。所以
//! 上游负载 ∝ 不同 symbol 数，不随连接数或 API 实例数增长（每个 shard 只有
//! 一个 poller 在拉）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use roostbot_market::{MarketProvider, SnapshotKind};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::backend::{MemoryBackend, RedisBackend, StreamBackend};
use crate::config::StreamConfig;
use crate::error::StreamError;
use crate::shard::shard_of;
use crate::tick::{MarketSnapshot, Tick, now_ms, parse_snapshots};

/// 推送服务（一个 API 节点一个）。
pub struct MarketStream {
    backend: Arc<dyn StreamBackend>,
    /// `None` 只出现在单测 / 能力探测里；生产 [`MarketStream::from_env`] 要求有。
    provider: Option<Arc<dyn MarketProvider>>,
    config: StreamConfig,
    owner: String,
    connections: AtomicUsize,
    /// 写缓冲满而被丢掉的帧数（本节点累计；latest-wins 的代价，不是错误）。
    dropped_frames: AtomicU64,
    started: AtomicBool,
}

impl std::fmt::Debug for MarketStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MarketStream")
            .field("config", &self.config)
            .field("owner", &self.owner)
            .field("connections", &self.connections.load(Ordering::Relaxed))
            .field(
                "dropped_frames",
                &self.dropped_frames.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl MarketStream {
    fn new(
        backend: Arc<dyn StreamBackend>,
        provider: Option<Arc<dyn MarketProvider>>,
        config: StreamConfig,
    ) -> Self {
        Self {
            backend,
            provider,
            config,
            owner: format!("api-{}", Uuid::now_v7()),
            connections: AtomicUsize::new(0),
            dropped_frames: AtomicU64::new(0),
            started: AtomicBool::new(false),
        }
    }

    /// 内存后端（单测 / 离线演示）：没有 provider，poller 不会打上游。
    #[must_use]
    pub fn memory(config: StreamConfig) -> Arc<Self> {
        let backend = MemoryBackend::new(&config);
        Arc::new(Self::new(Arc::new(backend), None, config))
    }

    /// 内存后端 + 假 provider（poller 去重测试）。
    #[must_use]
    pub fn memory_with_provider(
        provider: Arc<dyn MarketProvider>,
        config: StreamConfig,
    ) -> Arc<Self> {
        let backend = MemoryBackend::new(&config);
        Arc::new(Self::new(Arc::new(backend), Some(provider), config))
    }

    /// 按环境变量构造：开关没开返回 `Ok(None)`；Redis 连不上也返回
    /// `Ok(None)`（**降级**，HTTP 轮询继续），配置取值非法返回 `Err`。
    ///
    /// # Errors
    /// [`StreamError::Config`]：数字 / 分片数非法。
    pub async fn from_env(
        provider: Option<Arc<dyn MarketProvider>>,
    ) -> Result<Option<Arc<Self>>, StreamError> {
        if !StreamConfig::enabled_from_env() {
            return Ok(None);
        }
        let config = StreamConfig::from_env()?;
        let Some(provider) = provider else {
            tracing::warn!("ROOSTBOT_MARKET_WS=1 但没有可用的行情 provider；推送关闭，继续轮询");
            return Ok(None);
        };
        let url = StreamConfig::redis_url_from_env();
        match RedisBackend::connect(&url, &config).await {
            Ok(backend) => {
                tracing::info!(
                    redis = %url,
                    shards = config.shards,
                    poll_ms = config.poll_interval.as_millis(),
                    "行情实时推送已启用（Redis 兴趣集合 + poller + WS）"
                );
                Ok(Some(Arc::new(Self::new(
                    Arc::new(backend),
                    Some(provider),
                    config,
                ))))
            }
            Err(err) => {
                tracing::warn!(
                    redis = %url,
                    error = %err,
                    "行情实时推送不可用（Redis 连接失败）：降级为 HTTP 轮询"
                );
                Ok(None)
            }
        }
    }

    /// 启动每个 shard 的 poller。重复调用是 no-op。
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        for shard in 0..self.config.shards {
            let service = Arc::clone(self);
            tokio::spawn(async move { service.run_poller(shard).await });
        }
    }

    /// 运行参数。
    #[must_use]
    pub fn config(&self) -> &StreamConfig {
        &self.config
    }

    /// 本节点当前的 WS 连接数（`/status` 用）。
    #[must_use]
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    /// 连接建立。
    pub fn connection_opened(&self) {
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    /// 连接关闭。
    pub fn connection_closed(&self) {
        self.connections.fetch_sub(1, Ordering::Relaxed);
    }

    /// 记一笔"写缓冲满、这一帧被丢掉"（`/status` 的 `dropped_frames`）。
    ///
    /// 丢的是**旧的最新值**：下一轮 poll 会带来更新的值，所以这是 latest-wins
    /// 的正常代价，不是背压失败。计数只用于观测（压测 / 慢客户端定位）。
    pub fn frame_dropped(&self, count: u64) {
        if count > 0 {
            self.dropped_frames.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// 本节点累计丢掉的帧数。
    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 订阅一组 symbol（每个 +1 watcher）。**幂等性由调用方保证**：同一条连接
    /// 重复订阅同一个 symbol 不会再 +1（连接自己维护已订阅集合）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn subscribe_symbols(&self, symbols: &[String]) -> Result<(), StreamError> {
        for symbol in dedupe(symbols) {
            self.backend.interest_add(&symbol).await?;
        }
        Ok(())
    }

    /// 退订一组 symbol（每个 -1 watcher；降到 0 进入 30s 宽限期）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn unsubscribe_symbols(&self, symbols: &[String]) -> Result<(), StreamError> {
        for symbol in dedupe(symbols) {
            self.backend.interest_remove(&symbol).await?;
        }
        Ok(())
    }

    /// 读首帧快照。缺的 symbol 不在返回里（调用方补占位行）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn snapshots(&self, symbols: &[String]) -> Result<Vec<MarketSnapshot>, StreamError> {
        let mut out = Vec::with_capacity(symbols.len());
        for symbol in symbols {
            if let Some(snapshot) = self.backend.snapshot_get(symbol).await? {
                out.push(snapshot);
            }
        }
        Ok(out)
    }

    /// 首帧：先读现有快照；缺的等 poller 最多 `first_snapshot_wait`，仍缺就
    /// 返回只有 symbol 的占位行（前端画横线，等随后的 tick 补）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn first_snapshot(
        &self,
        symbols: &[String],
    ) -> Result<Vec<MarketSnapshot>, StreamError> {
        let deadline = Instant::now() + self.config.first_snapshot_wait;
        loop {
            let rows = self.snapshots(symbols).await?;
            let missing = symbols.len().saturating_sub(rows.len());
            if missing == 0 || Instant::now() >= deadline {
                return Ok(fill_missing(symbols, rows));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// 节点内 tick 订阅。
    #[must_use]
    pub fn subscribe_ticks(&self) -> broadcast::Receiver<Tick> {
        self.backend.subscribe()
    }

    /// 某个 symbol 当前的 watcher 数（0 = 宽限期内，或已无人看）。
    ///
    /// 只读观测用（`/ws/v1/market-data/status` 与测试断言"退订真的释放了"）；
    /// poller 的调度不依赖它。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn watchers(&self, symbol: &str) -> Result<i64, StreamError> {
        let shard = shard_of(symbol, self.config.shards);
        Ok(self
            .backend
            .interest_symbols(shard)
            .await?
            .into_iter()
            .find(|entry| entry.symbol == symbol)
            .map_or(0, |entry| entry.watchers))
    }

    /// 手工写一条快照（测试 / 预热用）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn store_snapshot(&self, snapshot: &MarketSnapshot) -> Result<(), StreamError> {
        self.backend.snapshot_put(snapshot).await
    }

    /// 手工发一条 tick（测试 / 其它写入方用）。
    ///
    /// # Errors
    /// Redis 不可用。
    pub async fn publish_tick(&self, tick: &Tick) -> Result<(), StreamError> {
        self.backend.publish(tick).await
    }

    /// poller 的一轮：拿租约 → 清宽限期 → 读兴趣 → 批量拉上游 → 写快照 +
    /// 发 tick。返回本轮发出的 tick（测试断言用）。
    ///
    /// # Errors
    /// Redis 或上游失败。poller 任务里只记日志，不退出。
    pub async fn poll_shard(&self, shard: u32) -> Result<Vec<Tick>, StreamError> {
        if !self.backend.refresh_lease(shard, &self.owner).await? {
            return Ok(Vec::new());
        }
        // 宽限期清理放在 poll 里：不额外起定时器，租约持有者负责。
        match self.backend.sweep_released(shard, Instant::now()).await {
            Ok(removed) if !removed.is_empty() => {
                tracing::debug!(shard, removed = ?removed, "行情兴趣宽限期到，清理 symbol");
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(shard, error = %err, "清理行情兴趣宽限期失败"),
        }

        let Some(provider) = self.provider.as_ref() else {
            return Ok(Vec::new());
        };
        let entries = self.backend.interest_symbols(shard).await?;
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let symbols: Vec<String> = entries.into_iter().map(|entry| entry.symbol).collect();

        let mut emitted = Vec::new();
        for chunk in symbols.chunks(self.config.batch_size.max(1)) {
            let value = provider.snapshots(SnapshotKind::Stocks, chunk).await?;
            let rows = parse_snapshots(&value, "stock");
            if rows.is_empty() {
                continue;
            }
            let first_seq = self.backend.next_seq(shard, rows.len() as u64).await?;
            let stamp = now_ms();
            for (index, snapshot) in rows.iter().enumerate() {
                // 只推本轮 shard 的 symbol（provider 可能回多 / 回的 symbol 大小写不同）。
                if shard_of(&snapshot.symbol, self.config.shards) != shard {
                    continue;
                }
                self.backend.snapshot_put(snapshot).await?;
                let seq = first_seq.saturating_add(index as u64);
                if let Some(tick) = snapshot.to_tick(seq, stamp) {
                    self.backend.publish(&tick).await?;
                    emitted.push(tick);
                }
            }
        }
        Ok(emitted)
    }

    async fn run_poller(self: Arc<Self>, shard: u32) {
        let mut interval = tokio::time::interval(self.config.poll_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_error: Option<(Instant, String)> = None;
        loop {
            interval.tick().await;
            match self.poll_shard(shard).await {
                Ok(_) => last_error = None,
                Err(err) => {
                    let message = err.to_string();
                    let should_log = last_error.as_ref().is_none_or(|(at, previous)| {
                        at.elapsed() >= Duration::from_secs(30) || previous != &message
                    });
                    if should_log {
                        tracing::warn!(shard, error = %message, "行情 poller 本轮失败（下一轮重试）");
                        last_error = Some((Instant::now(), message));
                    }
                }
            }
        }
    }
}

/// 归一化（去空白、去 `^`、大写）、去空、去重、保持原顺序。
///
/// 兴趣集合的键必须与 tick / 快照的 symbol 同一套写法，否则 `aapl` 与 `AAPL`
/// 会各算一个 watcher、各拉一次上游。
fn dedupe(symbols: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    symbols
        .iter()
        .map(|symbol| crate::session::normalize_symbol(symbol))
        .filter(|symbol| !symbol.is_empty() && seen.insert(symbol.clone()))
        .collect()
}

/// 给首帧补占位行：只有 symbol / market，价格字段全是 `null`。
fn fill_missing(symbols: &[String], mut rows: Vec<MarketSnapshot>) -> Vec<MarketSnapshot> {
    let present: std::collections::HashSet<String> =
        rows.iter().map(|row| row.symbol.clone()).collect();
    for symbol in symbols {
        if present.contains(symbol) {
            continue;
        }
        rows.push(MarketSnapshot {
            symbol: symbol.clone(),
            market: crate::shard::market_of(symbol).to_owned(),
            ..MarketSnapshot::default()
        });
    }
    rows
}

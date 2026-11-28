//! 推送层的外部状态：兴趣计数、快照、tick 发布/订阅、单写者租约、序号。
//!
//! 生产实现是 Redis（[`RedisBackend`]），测试 / 单进程演示用内存实现
//! （[`MemoryBackend`]）。两者语义必须一致，尤其是：
//!
//! - **兴趣集合是 symbol 集合，不是连接集合**：`count` 只表示"多少 watcher"，
//!   poller 每轮按 symbol 去重拉一次上游。
//! - **最后一个 watcher 退订后不立刻消失**：保留 `release_grace`（默认 30s），
//!   期间继续轮询；宽限期后由 `sweep_released` 清掉。
//! - **租约是单写者**：同一 shard 全集群只有一个 poller 能拉上游。

mod memory;
mod redis_backend;

use std::time::Instant;

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::error::StreamError;
use crate::tick::{MarketSnapshot, Tick};

pub use memory::MemoryBackend;
pub use redis_backend::RedisBackend;

/// 兴趣集合里的一条：symbol 与 watcher 数（可以为 0，正在宽限期）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterestEntry {
    /// 归一化 symbol。
    pub symbol: String,
    /// watcher 数；0 表示所有 watcher 已退订、等待宽限期回收。
    pub watchers: i64,
}

/// 推送层后端。所有方法都可能在 Redis 故障时返回 [`StreamError::Redis`]，
/// 调用方按"这一轮不推"处理，不把异常扩散到 HTTP 行情读接口。
#[async_trait]
pub trait StreamBackend: Send + Sync + std::fmt::Debug {
    /// watcher +1，返回新的计数。
    async fn interest_add(&self, symbol: &str) -> Result<i64, StreamError>;

    /// watcher -1；降到 0 时登记宽限期，返回 0。
    async fn interest_remove(&self, symbol: &str) -> Result<i64, StreamError>;

    /// 某 shard 上全部 symbol（含宽限期内的 0 计数）。
    async fn interest_symbols(&self, shard: u32) -> Result<Vec<InterestEntry>, StreamError>;

    /// 清掉宽限期已过且计数仍为 0 的 symbol；返回被清掉的 symbol。
    ///
    /// `now` 显式传入：测试用未来时刻验证 30s 清理，不需要真的 sleep。
    async fn sweep_released(&self, shard: u32, now: Instant) -> Result<Vec<String>, StreamError>;

    /// 读首帧快照；过期 / 不存在返回 `None`。
    async fn snapshot_get(&self, symbol: &str) -> Result<Option<MarketSnapshot>, StreamError>;

    /// 写首帧快照（带 TTL）。
    async fn snapshot_put(&self, snapshot: &MarketSnapshot) -> Result<(), StreamError>;

    /// 发布一条 tick（Redis Pub/Sub；内存实现直接扇出）。
    async fn publish(&self, tick: &Tick) -> Result<(), StreamError>;

    /// 节点内 tick 订阅。Redis 实现由后台 Pub/Sub 任务喂一个 broadcast 通道；
    /// 慢订阅者会收到 `Lagged`，调用方按 latest-wins 继续。
    fn subscribe(&self) -> broadcast::Receiver<Tick>;

    /// 分配 `count` 个连续序号，返回第一个。
    async fn next_seq(&self, shard: u32, count: u64) -> Result<u64, StreamError>;

    /// 续租；返回是否持有该 shard 的写者资格。
    async fn refresh_lease(&self, shard: u32, owner: &str) -> Result<bool, StreamError>;

    /// 主动释放租约（只释放自己的）。
    async fn release_lease(&self, shard: u32, owner: &str) -> Result<(), StreamError>;
}

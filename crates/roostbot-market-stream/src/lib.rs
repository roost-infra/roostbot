//! 行情实时推送：兴趣集合 + 单写者 poller + WebSocket 扇出。
//!
//! 设计见 `docs/design/market-streaming.md`。这个 crate **只做传输与调度**：
//!
//! - 上游仍由 [`roostbot_market`] 的 provider（东财 → 腾讯 → 新浪 + 熔断）拉，
//!   这里不新增 HTTP 客户端；poller 复用同一个 provider，所以备源 / 熔断 /
//!   缓存语义与 HTTP 行情一致。
//! - 状态放 Redis：`md:interest:{shard}`（兴趣计数）、`md:snap:{symbol}`
//!   （首帧）、`md:tick:{shard}`（Pub/Sub）、`md:poller:lease:{shard}`
//!   （单写者租约）、`md:seq:{shard}`（序号）。Redis 不可用 = 推送不可用，
//!   **不是**行情不可用：API 继续走原来的 HTTP 轮询。
//! - WebSocket 协议见 [`session`] 与 `roostbot-api` 的
//!   `routes::market_ws`：首帧 `snapshot`、随后 `tick`、`ping` / `pong`。
//!
//! ## 为什么是独立 crate
//!
//! `roostbot-market` 是纯数据源（无 axum、无 Redis、无 tokio 运行时依赖），
//! 把推送塞进去会让行情工具 / 单测被动拖上 Redis 与 WebSocket 依赖。独立
//! crate 也让"推送坏了"与"行情读坏了"在依赖图上就是两件事。

pub mod backend;
pub mod config;
pub mod error;
pub mod service;
pub mod session;
pub mod shard;
pub mod tick;

pub use backend::{InterestEntry, MemoryBackend, RedisBackend, StreamBackend};
pub use config::StreamConfig;
pub use error::StreamError;
pub use service::MarketStream;
pub use session::{
    ClientMessage, PendingTicks, TooManySymbols, normalize_symbol, normalize_symbols,
    parse_symbol_list,
};
pub use shard::{market_of, shard_of};
pub use tick::{
    MarketSnapshot, Tick, error_frame, now_ms, parse_snapshots, ping_frame, snapshot_frame,
    tick_frame,
};

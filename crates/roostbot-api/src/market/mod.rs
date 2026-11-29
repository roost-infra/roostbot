//! 行情 / 新闻的**外部代理层**：转发上游 + 缓存 + 限流退避。
//!
//! 这里没有行情库，也不计算任何指标：
//! - 上游由 `ROOSTBOT_MARKET_BASE_URL` 指定，未配置时数据接口一律
//!   **503 `market_unconfigured`**，绝不返回空数组或伪造数据；
//! - 成功响应写入 `market_cache`（Postgres）或内存（无库模式），**缓存命中时
//!   不访问上游**；
//! - 缓存过期后仍保留，用于上游失败时降级：返回旧数据但标 `stale: true` 并
//!   带原始 `as_of`，不把旧数据伪装成新数据；
//! - 上游 429 时按 `Retry-After` 进入退避窗口，窗口内不再打上游；
//! - 连续失败记在 `MarketStore::upstream_health`，`/market-data/status` 如实回显。
//!
//! 形状见 `docs/contracts/market-data.md`。

pub mod native;
pub mod proxy;

pub use proxy::{Forward, Shape, encode_segment, forward, status};

use crate::state::AppState;

use std::sync::OnceLock;
use std::time::Duration;

/// 上游请求超时。行情接口是交互式读，宁可快速失败让前端重试。
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);

/// 上游 429 没给 `Retry-After` 时的默认退避。
pub const DEFAULT_RETRY_AFTER_SECS: u64 = 10;

/// 共享 HTTP 客户端：连接池只建一次，避免每个请求重新握手。
///
/// 基地址来自配置、路径来自固定路由表，不拼接用户输入的绝对 URL。
pub(crate) fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(UPSTREAM_TIMEOUT)
            .user_agent("roostbot-market-proxy")
            .build()
            .expect("构造 HTTP 客户端失败")
    })
}

/// 各个接口的缓存新鲜期。数据越"实时"，TTL 越短。
pub mod ttl {
    use std::time::Duration;

    /// 快照 / 实时报价。
    pub const SNAPSHOT: Duration = Duration::from_secs(5);
    /// 盘中形态与搜索。
    pub const INTRADAY: Duration = Duration::from_secs(30);
    /// 日线与 K 线。
    pub const DAILY: Duration = Duration::from_secs(60);
    /// 交易日历 / 市场状态。
    pub const MARKET_STATUS: Duration = Duration::from_secs(15);
    /// 概览 / 分析师数据这类低频数据。
    pub const FUNDAMENTAL: Duration = Duration::from_secs(300);
    /// A 股聚合（`/ashare/*`）：全市场 clist 翻页重，45s 内共享同一份结果。
    pub const ASHARE: Duration = Duration::from_secs(45);
    /// A 股盘中池子 / 盘口异动（push2ex，ADR 0030）：30s 级数据，前端也按 30s 轮询。
    pub const ASHARE_INTRADAY: Duration = Duration::from_secs(30);
    /// 组合风险：日线一天最多变一次，5 分钟内共享同一份结果（#172）。
    pub const COMBO_RISK: Duration = Duration::from_secs(300);
    /// 股票名称映射（几乎不变）。
    pub const NAMES: Duration = Duration::from_secs(3600);
    /// 新闻列表 / 详情。
    pub const NEWS: Duration = Duration::from_secs(60);
    /// bot 市场列表（外部商店，更新慢）。
    pub const MARKETPLACE: Duration = Duration::from_secs(300);
    /// 无缓存（按用户隔离或写操作）。
    pub const NONE: Option<Duration> = None;
}

/// 这台部署是否启用**原生**行情数据源。
///
/// 与"上游是否配置"分开：`ROOSTBOT_MARKET_BASE_URL` 配了优先走代理，没配时
/// 只要没有被 `ROOSTBOT_MARKET_DISABLED=1` 显式关掉，就由
/// [`native`]（东方财富）兜底。
#[must_use]
pub fn native_available(state: &AppState) -> bool {
    state.market_provider.is_some() && !state.settings.market_disabled
}

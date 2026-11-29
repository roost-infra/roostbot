//! 每日市场洞察存储：按用户缓存当日生成结果。
//!
//! 形状照 [`crate::UserCenterStore`]：只读写事实，不关心 HTTP，也不关心模型。
//! 选择逻辑在 `AppState`：有 `DATABASE_URL` 走 [`PgInsightStore`]，否则走
//! [`MemoryInsightStore`]，契约测试全部离网。
//!
//! **幂等键在存储层**：`(user_id, generation_key)` 唯一。API 先
//! [`InsightStore::claim`] 抢生成权，抢到才调模型；已完成的行直接复用。
//! 这样并发 generate 不会重复烧模型（AGENTS.md 第 4 条）。

pub mod memory;
pub mod pg;

pub use memory::MemoryInsightStore;
pub use pg::PgInsightStore;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use thiserror::Error;

/// `generating` 行超过这个时长视为进程崩溃遗留，允许重新抢占。
pub const GENERATION_STALE_SECS: i64 = 300;

pub const STATUS_GENERATING: &str = "generating";
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_FAILED: &str = "failed";

#[derive(Debug, Error)]
pub enum InsightStoreError {
    #[error("存储不可用: {0}")]
    Unavailable(String),
    #[error("状态冲突: {0}")]
    Conflict(String),
}

/// 一条洞察。时间是 UTC，API 层再格式化成 RFC 3339。
#[derive(Debug, Clone, PartialEq)]
pub struct InsightRecord {
    pub id: String,
    pub user_id: String,
    pub kind: String,
    pub generation_key: String,
    pub status: String,
    pub headline: String,
    pub summary: String,
    pub topics: Value,
    pub content: Value,
    pub sources: Value,
    pub model: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// 一次生成的最终内容。
#[derive(Debug, Clone, Default)]
pub struct InsightCompletion {
    pub headline: String,
    pub summary: String,
    pub topics: Value,
    pub content: Value,
    pub sources: Value,
    pub model: Option<String>,
}

/// 抢占生成权的结果。
#[derive(Debug)]
pub enum ClaimOutcome {
    /// 拿到生成权（新行，或接管失败 / 超时行）。
    Claimed(InsightRecord),
    /// 已有完成行：直接复用，不调模型。
    Completed(InsightRecord),
    /// 另一个请求正在生成。
    InProgress(InsightRecord),
}

#[async_trait]
pub trait InsightStore: Send + Sync + std::fmt::Debug {
    /// 抢占当日生成权。
    async fn claim(
        &self,
        user_id: &str,
        kind: &str,
        generation_key: &str,
        stale_before: DateTime<Utc>,
    ) -> Result<ClaimOutcome, InsightStoreError>;

    /// 把生成权落成完成行（CAS：只有 `generating` 行能完成）。
    async fn complete(
        &self,
        id: &str,
        completion: InsightCompletion,
    ) -> Result<InsightRecord, InsightStoreError>;

    /// 标记失败；保留行让前端看到明确错误，也允许下一次 generate 重试。
    async fn fail(&self, id: &str, error: &str) -> Result<(), InsightStoreError>;

    /// 按 id + 用户读；越权与不存在同形（`None`）。
    async fn get(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<Option<InsightRecord>, InsightStoreError>;

    /// 当前用户从 `since` 起的完成行，最新在前。
    async fn list_since(
        &self,
        user_id: &str,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<InsightRecord>, InsightStoreError>;
}

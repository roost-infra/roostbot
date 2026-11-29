//! 订单尝试账本（只读面，issue #201）。
//!
//! 一行是**一次下单授权**的状态：模型要下什么、用户批没批、券商回了什么。
//! 与前端 `OrderAttempt`（`web/src/pages/ChatAgent/utils/api/orders.ts`）同形，
//! 金额 / 数量保持 decimal string。
//!
//! 归属校验在 API 层：列表查询按 `user_id` 过滤，详情取整行后比较。存储层
//! 只负责持久化与排序，不把 HTTP 状态码带进来。
//!
//! 两个实现：[`MemoryOrderStore`]（无数据库 / 契约测试）与 [`PgOrderStore`]
//! （迁移 `0050_order_attempts.sql`）。

pub mod memory;
pub mod pg;

pub use memory::MemoryOrderStore;
pub use pg::PgOrderStore;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::StoreError;

/// 一行订单尝试。可空字段与前端一一对应；`user_id` 只在存储层使用，不出网。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OrderAttempt {
    pub attempt_id: Uuid,
    #[serde(skip)]
    pub user_id: String,
    pub thread_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub conversation_response_id: Option<String>,
    pub vendor: String,
    pub server: Option<String>,
    pub tool: Option<String>,
    pub action: Option<String>,
    pub mode: Option<String>,
    pub account_ref: Option<String>,
    pub asset_class: Option<String>,
    pub order: Option<Value>,
    pub status: String,
    pub approval_required: bool,
    pub decided_at: Option<String>,
    pub decision_message: Option<String>,
    pub executed_at: Option<String>,
    pub completed_at: Option<String>,
    pub vendor_order_id: Option<String>,
    pub filled_qty: Option<String>,
    pub avg_fill_price: Option<String>,
    pub fees: Option<Value>,
    pub action_url: Option<String>,
    pub route: Option<Value>,
    pub failure: Option<Value>,
    pub parent_attempt_id: Option<Uuid>,
    pub unlisted_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl OrderAttempt {
    /// 一条最小可用的已成交尝试（测试 / 回填脚本的起点）。
    #[must_use]
    pub fn new(
        attempt_id: Uuid,
        user_id: impl Into<String>,
        vendor: impl Into<String>,
        status: impl Into<String>,
    ) -> Self {
        Self {
            attempt_id,
            user_id: user_id.into(),
            thread_id: None,
            workspace_id: None,
            conversation_response_id: None,
            vendor: vendor.into(),
            server: None,
            tool: None,
            action: None,
            mode: None,
            account_ref: None,
            asset_class: None,
            order: None,
            status: status.into(),
            approval_required: false,
            decided_at: None,
            decision_message: None,
            executed_at: None,
            completed_at: None,
            vendor_order_id: None,
            filled_qty: None,
            avg_fill_price: None,
            fees: None,
            action_url: None,
            route: None,
            failure: None,
            parent_attempt_id: None,
            unlisted_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

/// 列表与详情返回的一页。
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct OrderPage {
    pub items: Vec<OrderAttempt>,
    pub next_cursor: Option<String>,
}

/// 列表过滤。`statuses` 是前端展开后的**精确状态**；空 = 不过滤。
#[derive(Debug, Clone, Default)]
pub struct OrderQuery {
    pub vendor: Option<String>,
    pub mode: Option<String>,
    pub statuses: Vec<String>,
    pub asset_class: Option<String>,
    /// 上一页最后一行的 `attempt_id`。
    pub cursor: Option<Uuid>,
    /// 本页期望条数（不含探测用的 +1）。
    pub limit: usize,
}

#[async_trait]
pub trait OrderStore: Send + Sync + std::fmt::Debug {
    /// 写入一行（时间戳为空时由存储补当前 UTC 时间）。
    ///
    /// 现有交易链路还没有接进这里；接口先给回填 / 测试一个确定入口。
    async fn insert(&self, attempt: OrderAttempt) -> Result<OrderAttempt, StoreError>;

    /// 按 id 取整行（不带归属判断）。
    async fn find(&self, attempt_id: Uuid) -> Result<Option<OrderAttempt>, StoreError>;

    /// 当前用户的一页，新的在前。
    async fn list(&self, user_id: &str, query: &OrderQuery) -> Result<OrderPage, StoreError>;
}

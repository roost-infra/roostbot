//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 归属过滤 / keyset 排序 / 状态过滤都由 SQL 保证（见 `OrderRepo`）。

use async_trait::async_trait;
use roostbot_db::{NewOrderAttemptRow, OrderAttemptRow, OrderListFilter, OrderRepo};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::order::{OrderAttempt, OrderPage, OrderQuery, OrderStore};

#[derive(Debug, Clone)]
pub struct PgOrderStore {
    pool: PgPool,
}

impl PgOrderStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn from_row(row: OrderAttemptRow) -> OrderAttempt {
    OrderAttempt {
        attempt_id: row.attempt_id,
        user_id: row.user_id,
        thread_id: row.thread_id,
        workspace_id: row.workspace_id,
        conversation_response_id: row.conversation_response_id,
        vendor: row.vendor,
        server: row.server,
        tool: row.tool,
        action: row.action,
        mode: row.mode,
        account_ref: row.account_ref,
        asset_class: row.asset_class,
        order: row.order,
        status: row.status,
        approval_required: row.approval_required,
        decided_at: row.decided_at,
        decision_message: row.decision_message,
        executed_at: row.executed_at,
        completed_at: row.completed_at,
        vendor_order_id: row.vendor_order_id,
        filled_qty: row.filled_qty,
        avg_fill_price: row.avg_fill_price,
        fees: row.fees,
        action_url: row.action_url,
        route: row.route,
        failure: row.failure,
        parent_attempt_id: row.parent_attempt_id,
        unlisted_at: row.unlisted_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn text(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

#[async_trait]
impl OrderStore for PgOrderStore {
    async fn insert(&self, attempt: OrderAttempt) -> Result<OrderAttempt, StoreError> {
        let new = NewOrderAttemptRow {
            attempt_id: attempt.attempt_id,
            user_id: &attempt.user_id,
            thread_id: attempt.thread_id,
            workspace_id: attempt.workspace_id,
            conversation_response_id: attempt.conversation_response_id.as_deref(),
            vendor: &attempt.vendor,
            server: attempt.server.as_deref(),
            tool: attempt.tool.as_deref(),
            action: attempt.action.as_deref(),
            mode: attempt.mode.as_deref(),
            account_ref: attempt.account_ref.as_deref(),
            asset_class: attempt.asset_class.as_deref(),
            order: attempt.order.as_ref(),
            status: &attempt.status,
            approval_required: attempt.approval_required,
            decided_at: attempt.decided_at.as_deref(),
            decision_message: attempt.decision_message.as_deref(),
            executed_at: attempt.executed_at.as_deref(),
            completed_at: attempt.completed_at.as_deref(),
            vendor_order_id: attempt.vendor_order_id.as_deref(),
            filled_qty: attempt.filled_qty.as_deref(),
            avg_fill_price: attempt.avg_fill_price.as_deref(),
            fees: attempt.fees.as_ref(),
            action_url: attempt.action_url.as_deref(),
            route: attempt.route.as_ref(),
            failure: attempt.failure.as_ref(),
            parent_attempt_id: attempt.parent_attempt_id,
            unlisted_at: attempt.unlisted_at.as_deref(),
            created_at: text(&attempt.created_at),
            updated_at: text(&attempt.updated_at),
        };
        let row = OrderRepo::insert(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(from_row(row))
    }

    async fn find(&self, attempt_id: Uuid) -> Result<Option<OrderAttempt>, StoreError> {
        let row = OrderRepo::find(&self.pool, attempt_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(row.map(from_row))
    }

    async fn list(&self, user_id: &str, query: &OrderQuery) -> Result<OrderPage, StoreError> {
        let filter = OrderListFilter {
            vendor: query.vendor.as_deref(),
            mode: query.mode.as_deref(),
            statuses: &query.statuses,
            asset_class: query.asset_class.as_deref(),
            cursor: query.cursor,
            limit: query.limit.saturating_add(1),
        };
        let mut rows = OrderRepo::list(&self.pool, user_id, &filter)
            .await
            .map_err(|err| db_error(&err))?;
        let next_cursor = if rows.len() > query.limit && query.limit > 0 {
            Some(rows[query.limit - 1].attempt_id.to_string())
        } else {
            None
        };
        rows.truncate(query.limit);
        Ok(OrderPage {
            items: rows.into_iter().map(from_row).collect(),
            next_cursor,
        })
    }
}

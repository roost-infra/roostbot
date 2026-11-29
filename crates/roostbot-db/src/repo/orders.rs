//! 订单尝试账本仓储（迁移 `0050_order_attempts.sql`）。
//!
//! 只读面的查询约定：
//! - **归属在 SQL 里**：`list` 永远带 `user_id = $1`，详情由 API 取整行后比较
//!   `user_id`（其他用户 403、不存在 404）；
//! - 列表是 keyset 分页：`(created_at desc, attempt_id desc)`，游标为上一页最后
//!   一行的 `attempt_id`；
//! - 状态过滤是**精确状态**的 `= any($n)`；前端把状态组展开成多个值后再发。
//!
//! 时间戳统一按 UTC、毫秒精度、RFC 3339 输出（与 `docs/contracts/api-v1.md` §1 一致）。

use std::fmt::Write as _;

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `timestamptz` → RFC 3339（UTC，毫秒，`Z`）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn columns() -> String {
    format!(
        "attempt_id, user_id, thread_id, workspace_id, conversation_response_id, vendor, server, \
         tool, action, mode, account_ref, asset_class, \"order\", status, approval_required, \
         to_char(decided_at at time zone 'UTC', {RFC3339_SQL}) as decided_at, decision_message, \
         to_char(executed_at at time zone 'UTC', {RFC3339_SQL}) as executed_at, \
         to_char(completed_at at time zone 'UTC', {RFC3339_SQL}) as completed_at, \
         vendor_order_id, filled_qty, avg_fill_price, fees, action_url, route, failure, \
         parent_attempt_id, \
         to_char(unlisted_at at time zone 'UTC', {RFC3339_SQL}) as unlisted_at, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

/// 一行订单尝试。可空的 JSON / 时间戳保持线上形状，映射交给存储层。
#[derive(Debug, Clone, FromRow)]
pub struct OrderAttemptRow {
    pub attempt_id: Uuid,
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
    pub order: Option<serde_json::Value>,
    pub status: String,
    pub approval_required: bool,
    pub decided_at: Option<String>,
    pub decision_message: Option<String>,
    pub executed_at: Option<String>,
    pub completed_at: Option<String>,
    pub vendor_order_id: Option<String>,
    pub filled_qty: Option<String>,
    pub avg_fill_price: Option<String>,
    pub fees: Option<serde_json::Value>,
    pub action_url: Option<String>,
    pub route: Option<serde_json::Value>,
    pub failure: Option<serde_json::Value>,
    pub parent_attempt_id: Option<Uuid>,
    pub unlisted_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 建一行尝试的输入。空字符串的时间戳按"由数据库取 now()"处理。
#[derive(Debug, Clone)]
pub struct NewOrderAttemptRow<'a> {
    pub attempt_id: Uuid,
    pub user_id: &'a str,
    pub thread_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub conversation_response_id: Option<&'a str>,
    pub vendor: &'a str,
    pub server: Option<&'a str>,
    pub tool: Option<&'a str>,
    pub action: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub account_ref: Option<&'a str>,
    pub asset_class: Option<&'a str>,
    pub order: Option<&'a serde_json::Value>,
    pub status: &'a str,
    pub approval_required: bool,
    pub decided_at: Option<&'a str>,
    pub decision_message: Option<&'a str>,
    pub executed_at: Option<&'a str>,
    pub completed_at: Option<&'a str>,
    pub vendor_order_id: Option<&'a str>,
    pub filled_qty: Option<&'a str>,
    pub avg_fill_price: Option<&'a str>,
    pub fees: Option<&'a serde_json::Value>,
    pub action_url: Option<&'a str>,
    pub route: Option<&'a serde_json::Value>,
    pub failure: Option<&'a serde_json::Value>,
    pub parent_attempt_id: Option<Uuid>,
    pub unlisted_at: Option<&'a str>,
    pub created_at: Option<&'a str>,
    pub updated_at: Option<&'a str>,
}

/// 列表过滤条件；`statuses` 为空表示不过滤状态。
#[derive(Debug, Clone)]
pub struct OrderListFilter<'a> {
    pub vendor: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub statuses: &'a [String],
    pub asset_class: Option<&'a str>,
    pub cursor: Option<Uuid>,
    /// 已包含 `+1`（用于判断还有没有下一页）。
    pub limit: usize,
}

#[derive(Debug, Clone, Default)]
pub struct OrderRepo;

impl OrderRepo {
    /// 插入一行并回读（列默认值与 `now()` 由数据库补齐）。
    pub async fn insert(
        pool: &PgPool,
        new: &NewOrderAttemptRow<'_>,
    ) -> Result<OrderAttemptRow, sqlx::Error> {
        let sql = format!(
            "insert into order_attempts \
                 (attempt_id, user_id, thread_id, workspace_id, conversation_response_id, vendor, \
                  server, tool, action, mode, account_ref, asset_class, \"order\", status, \
                  approval_required, decided_at, decision_message, executed_at, completed_at, \
                  vendor_order_id, filled_qty, avg_fill_price, fees, action_url, route, failure, \
                  parent_attempt_id, unlisted_at, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16::timestamptz, $17, $18::timestamptz, $19::timestamptz, $20, $21, $22, \
                     $23, $24, $25, $26, $27, $28::timestamptz, \
                     coalesce($29::timestamptz, now()), coalesce($30::timestamptz, now())) \
             returning {}",
            columns()
        );
        sqlx::query_as::<_, OrderAttemptRow>(&sql)
            .bind(new.attempt_id)
            .bind(new.user_id)
            .bind(new.thread_id)
            .bind(new.workspace_id)
            .bind(new.conversation_response_id)
            .bind(new.vendor)
            .bind(new.server)
            .bind(new.tool)
            .bind(new.action)
            .bind(new.mode)
            .bind(new.account_ref)
            .bind(new.asset_class)
            .bind(new.order)
            .bind(new.status)
            .bind(new.approval_required)
            .bind(new.decided_at)
            .bind(new.decision_message)
            .bind(new.executed_at)
            .bind(new.completed_at)
            .bind(new.vendor_order_id)
            .bind(new.filled_qty)
            .bind(new.avg_fill_price)
            .bind(new.fees)
            .bind(new.action_url)
            .bind(new.route)
            .bind(new.failure)
            .bind(new.parent_attempt_id)
            .bind(new.unlisted_at)
            .bind(new.created_at)
            .bind(new.updated_at)
            .fetch_one(pool)
            .await
    }

    /// 按 attempt_id 取整行（**不带归属**：详情要区分"不存在"与"别人的"）。
    pub async fn find(
        pool: &PgPool,
        attempt_id: Uuid,
    ) -> Result<Option<OrderAttemptRow>, sqlx::Error> {
        let sql = format!(
            "select {} from order_attempts where attempt_id = $1",
            columns()
        );
        sqlx::query_as::<_, OrderAttemptRow>(&sql)
            .bind(attempt_id)
            .fetch_optional(pool)
            .await
    }

    /// 当前用户的一页（`limit` 已包含探测用的 `+1`）。
    pub async fn list(
        pool: &PgPool,
        user_id: &str,
        filter: &OrderListFilter<'_>,
    ) -> Result<Vec<OrderAttemptRow>, sqlx::Error> {
        let mut sql = format!(
            "select {} from order_attempts where user_id = $1",
            columns()
        );
        let mut next = 2usize;
        if filter.vendor.is_some() {
            write!(sql, " and vendor = ${next}").expect("写入 SQL 不会失败");
            next += 1;
        }
        if filter.mode.is_some() {
            write!(sql, " and mode = ${next}").expect("写入 SQL 不会失败");
            next += 1;
        }
        if filter.asset_class.is_some() {
            write!(sql, " and asset_class = ${next}").expect("写入 SQL 不会失败");
            next += 1;
        }
        if !filter.statuses.is_empty() {
            write!(sql, " and status = any(${next})").expect("写入 SQL 不会失败");
            next += 1;
        }
        if filter.cursor.is_some() {
            write!(
                sql,
                " and (created_at, attempt_id) < \
                 (select created_at, attempt_id from order_attempts where attempt_id = ${next})"
            )
            .expect("写入 SQL 不会失败");
            next += 1;
        }
        write!(
            sql,
            " order by created_at desc, attempt_id desc limit ${next}"
        )
        .expect("写入 SQL 不会失败");

        let mut query = sqlx::query_as::<_, OrderAttemptRow>(&sql).bind(user_id);
        if let Some(vendor) = filter.vendor {
            query = query.bind(vendor);
        }
        if let Some(mode) = filter.mode {
            query = query.bind(mode);
        }
        if let Some(asset_class) = filter.asset_class {
            query = query.bind(asset_class);
        }
        if !filter.statuses.is_empty() {
            query = query.bind(filter.statuses);
        }
        if let Some(cursor) = filter.cursor {
            query = query.bind(cursor);
        }
        query
            .bind(i64::try_from(filter.limit).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await
    }
}

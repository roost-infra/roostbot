//! 审批仓储（迁移 `0008_approvals.sql`）。
//!
//! 并发原语：
//! - `approvals_one_pending_per_item` 部分唯一索引：同一 item 不会出现两条 pending；
//! - 作答是 CAS：`update … where id = $1 and status = 'pending' and expires_at > now()`，
//!   只有赢家改到行（`rows_affected == 1`），输家据此回 409 并读到最终状态；
//! - 超时清扫只动 `status = 'pending' and expires_at <= $1` 的行，重复执行幂等——
//!   这正是它可以放进多副本 worker 的前提。
//!
//! 时间戳统一按 UTC、毫秒精度、RFC 3339 输出（与 `docs/contracts/api-v1.md` §1 一致）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `timestamptz` → RFC 3339（UTC，毫秒，`Z`）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn approval_columns() -> String {
    format!(
        "id, thread_id, run_id, turn_id, item_id, tool, action_kind, tool_call_id, arguments, risk, \
         status, decision, decision_message, decided_by, \
         to_char(decided_at at time zone 'UTC', {RFC3339_SQL}) as decided_at, \
         to_char(expires_at at time zone 'UTC', {RFC3339_SQL}) as expires_at, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, attempt_id"
    )
}

/// 一行审批。`status` / `decision` / `action_kind` 保持数据库字符串，
/// 由存储层映射成领域枚举。
#[derive(Debug, Clone, FromRow)]
pub struct ApprovalRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub run_id: Uuid,
    pub turn_id: Uuid,
    pub item_id: Uuid,
    pub tool: String,
    /// 迁移 0037：`tool_approval` / `workspace_create` / …（缺省 `tool_approval`）。
    pub action_kind: String,
    pub tool_call_id: Option<String>,
    pub arguments: serde_json::Value,
    pub risk: Option<String>,
    pub status: String,
    pub decision: Option<String>,
    pub decision_message: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<String>,
    pub expires_at: String,
    pub created_at: String,
    pub attempt_id: Option<Uuid>,
}

/// 建一条待决审批的输入（时间与状态由存储/数据库决定）。
#[derive(Debug, Clone)]
pub struct NewApprovalRow {
    pub id: Uuid,
    pub thread_id: Uuid,
    pub run_id: Uuid,
    pub turn_id: Uuid,
    pub item_id: Uuid,
    pub tool: String,
    pub action_kind: String,
    pub tool_call_id: Option<String>,
    pub arguments: serde_json::Value,
    pub risk: Option<String>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct ApprovalRepo;

impl ApprovalRepo {
    /// 插入待决审批；主键或"一 item 一 pending"冲突由数据库拒绝（错误码 23505）。
    pub async fn create(pool: &PgPool, new: &NewApprovalRow) -> Result<ApprovalRow, sqlx::Error> {
        sqlx::query(
            "insert into approvals \
                 (id, thread_id, run_id, turn_id, item_id, tool, action_kind, tool_call_id, \
                  arguments, risk, expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(new.id)
        .bind(new.thread_id)
        .bind(new.run_id)
        .bind(new.turn_id)
        .bind(new.item_id)
        .bind(&new.tool)
        .bind(&new.action_kind)
        .bind(&new.tool_call_id)
        .bind(&new.arguments)
        .bind(&new.risk)
        .bind(new.expires_at)
        .execute(pool)
        .await?;
        Self::get(pool, new.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn get(pool: &PgPool, id: Uuid) -> Result<Option<ApprovalRow>, sqlx::Error> {
        let sql = format!("select {} from approvals where id = $1", approval_columns());
        sqlx::query_as::<_, ApprovalRow>(&sql)
            .bind(id)
            .fetch_optional(pool)
            .await
    }

    /// 线程的待决审批，按创建时间升序（旧的先答）。
    pub async fn list_pending(
        pool: &PgPool,
        thread_id: Uuid,
    ) -> Result<Vec<ApprovalRow>, sqlx::Error> {
        let sql = format!(
            "select {} from approvals \
             where thread_id = $1 and status = 'pending' \
             order by created_at, id",
            approval_columns()
        );
        sqlx::query_as::<_, ApprovalRow>(&sql)
            .bind(thread_id)
            .fetch_all(pool)
            .await
    }

    /// CAS 作答：只有 pending 且未过期的行能被改。返回是否赢。
    ///
    /// `expires_at > now()` 让"刚过期、清扫还没跑"的作答也输掉——
    /// 数据库里的时间就是超时的权威，不必等 worker。
    pub async fn decide(
        pool: &PgPool,
        id: Uuid,
        status: &str,
        decision: &str,
        by: &str,
        message: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update approvals \
             set status = $2, decision = $3, decided_by = $4, decided_at = now(), \
                 decision_message = $5 \
             where id = $1 and status = 'pending' and expires_at > now()",
        )
        .bind(id)
        .bind(status)
        .bind(decision)
        .bind(by)
        .bind(message)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 把 `expires_at <= now` 的 pending 标成 expired（幂等）。返回改动行数。
    pub async fn expire_overdue(pool: &PgPool, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
        let affected = sqlx::query(
            "update approvals \
             set status = 'expired', decision = 'timeout', decided_at = $1 \
             where status = 'pending' and expires_at <= $1",
        )
        .bind(now)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(usize::try_from(affected).unwrap_or(usize::MAX))
    }

    /// 写线程级放行规则；已存在时保留原创建者（幂等）。
    pub async fn add_rule(
        pool: &PgPool,
        thread_id: Uuid,
        tool: &str,
        by: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into approval_rules (thread_id, tool, created_by) values ($1, $2, $3) \
             on conflict (thread_id, tool) do nothing",
        )
        .bind(thread_id)
        .bind(tool)
        .bind(by)
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn has_rule(pool: &PgPool, thread_id: Uuid, tool: &str) -> Result<bool, sqlx::Error> {
        let (exists,): (bool,) = sqlx::query_as(
            "select exists (select 1 from approval_rules where thread_id = $1 and tool = $2)",
        )
        .bind(thread_id)
        .bind(tool)
        .fetch_one(pool)
        .await?;
        Ok(exists)
    }
}

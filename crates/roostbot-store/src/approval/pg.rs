//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! CAS、部分唯一索引、过期过滤条件都在 SQL 里（见 `ApprovalRepo`），
//! 这里不重复实现并发规则。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_core::{ItemId, RunId, ThreadId, TurnId};
use roostbot_db::{ApprovalRepo, ApprovalRow, NewApprovalRow};
use sqlx::PgPool;
use uuid::Uuid;

use crate::approval::{
    Approval, ApprovalDecision, ApprovalStore, ApprovalStoreError, NewApproval, parse_status,
};

#[derive(Debug, Clone)]
pub struct PgApprovalStore {
    pool: PgPool,
}

impl PgApprovalStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> ApprovalStoreError {
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23505")
    {
        return ApprovalStoreError::Conflict(err.to_string());
    }
    ApprovalStoreError::Unavailable(err.to_string())
}

fn approval_from_row(row: ApprovalRow) -> Result<Approval, ApprovalStoreError> {
    Ok(Approval {
        id: row.id,
        thread_id: ThreadId::from_uuid(row.thread_id),
        run_id: RunId::from_uuid(row.run_id),
        turn_id: TurnId::from_uuid(row.turn_id),
        item_id: ItemId::from_uuid(row.item_id),
        tool: row.tool,
        action_kind: roostbot_core::ActionKind::parse(&row.action_kind).ok_or_else(|| {
            ApprovalStoreError::Unavailable(format!("未知 action_kind: {}", row.action_kind))
        })?,
        tool_call_id: row.tool_call_id,
        arguments: row.arguments,
        risk: row.risk,
        status: parse_status(&row.status)?,
        decision: row.decision,
        decision_message: row.decision_message,
        decided_by: row.decided_by,
        decided_at: row.decided_at,
        expires_at: row.expires_at,
        created_at: row.created_at,
        attempt_id: row.attempt_id,
    })
}

#[async_trait]
impl ApprovalStore for PgApprovalStore {
    async fn create_pending(&self, new: NewApproval) -> Result<Approval, ApprovalStoreError> {
        let row = ApprovalRepo::create(
            &self.pool,
            &NewApprovalRow {
                id: new.id,
                thread_id: new.thread_id.as_uuid(),
                run_id: new.run_id.as_uuid(),
                turn_id: new.turn_id.as_uuid(),
                item_id: new.item_id.as_uuid(),
                tool: new.tool,
                action_kind: new.action_kind.as_str().to_owned(),
                tool_call_id: new.tool_call_id,
                arguments: new.arguments,
                risk: new.risk,
                expires_at: new.expires_at,
            },
        )
        .await
        .map_err(|err| db_error(&err))?;
        approval_from_row(row)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Approval>, ApprovalStoreError> {
        ApprovalRepo::get(&self.pool, id)
            .await
            .map_err(|err| db_error(&err))?
            .map(approval_from_row)
            .transpose()
    }

    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<Approval>, ApprovalStoreError> {
        ApprovalRepo::list_pending(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(approval_from_row)
            .collect()
    }

    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        by: &str,
        message: Option<&str>,
    ) -> Result<bool, ApprovalStoreError> {
        ApprovalRepo::decide(
            &self.pool,
            id,
            decision.status().as_str(),
            decision.as_str(),
            by,
            message,
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn expire_overdue(&self, now: DateTime<Utc>) -> Result<usize, ApprovalStoreError> {
        ApprovalRepo::expire_overdue(&self.pool, now)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn add_rule(
        &self,
        thread_id: ThreadId,
        tool: &str,
        by: &str,
    ) -> Result<(), ApprovalStoreError> {
        ApprovalRepo::add_rule(&self.pool, thread_id.as_uuid(), tool, by)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn has_rule(&self, thread_id: ThreadId, tool: &str) -> Result<bool, ApprovalStoreError> {
        ApprovalRepo::has_rule(&self.pool, thread_id.as_uuid(), tool)
            .await
            .map_err(|err| db_error(&err))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::approval::ApprovalStatus;

    fn new_approval(thread_id: ThreadId, tool: &str, expires_in_secs: i64) -> NewApproval {
        let id = Uuid::now_v7();
        NewApproval {
            id,
            thread_id,
            run_id: RunId::now(),
            turn_id: TurnId::now(),
            // broker 的不变量：审批 id 就是 approval_request item 的 id。
            item_id: ItemId::from_uuid(id),
            tool: tool.to_owned(),
            action_kind: roostbot_core::ActionKind::ToolApproval,
            tool_call_id: Some("call_00_pg".to_owned()),
            arguments: json!({"path": "a.txt"}),
            risk: None,
            expires_at: Utc::now() + TimeDelta::seconds(expires_in_secs),
        }
    }

    /// 需要真实数据库：`DATABASE_URL=… cargo test -p roostbot-store -- --ignored`。
    ///
    /// 验证 `0008_approvals.sql` 的 DDL 与 `ApprovalRepo` 的 SQL（CAS / 过期 / 规则）。
    #[tokio::test]
    #[ignore = "需要 DATABASE_URL 指向已迁移的库"]
    async fn pg_approval_round_trip() {
        let url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");

        let thread_id = ThreadId::now();
        sqlx::query("insert into threads (id, user_id) values ($1, $2)")
            .bind(thread_id.as_uuid())
            .bind("user-1")
            .execute(&pool)
            .await
            .expect("建线程");

        let store = PgApprovalStore::new(pool.clone());
        let pending = store
            .create_pending(new_approval(thread_id, "write_file", 60))
            .await
            .expect("建待决审批");
        assert_eq!(pending.status, ApprovalStatus::Pending);
        assert_eq!(
            pending.item_id.as_uuid(),
            pending.id,
            "item_id = approval id"
        );

        // CAS：第一次赢，第二次输。
        assert!(
            store
                .decide(
                    pending.id,
                    ApprovalDecision::ApproveAlways,
                    "user-1",
                    Some("以后都行"),
                )
                .await
                .expect("作答")
        );
        assert!(
            !store
                .decide(pending.id, ApprovalDecision::Deny, "user-1", None)
                .await
                .expect("重复作答不应报错")
        );
        let decided = store.get(pending.id).await.expect("读回").expect("存在");
        assert_eq!(decided.status, ApprovalStatus::Approved);
        assert_eq!(decided.decision.as_deref(), Some("approve_always"));
        assert_eq!(
            decided.decision_message.as_deref(),
            Some("以后都行"),
            "decision_message 落库（终态保留）"
        );
        assert_eq!(decided.action_kind, roostbot_core::ActionKind::ToolApproval);
        assert_eq!(decided.tool_call_id.as_deref(), Some("call_00_pg"));
        assert_eq!(decided.decided_by.as_deref(), Some("user-1"));

        // 规则幂等写入。
        store
            .add_rule(thread_id, "write_file", "user-1")
            .await
            .expect("写规则");
        store
            .add_rule(thread_id, "write_file", "user-1")
            .await
            .expect("重复写规则");
        assert!(
            store
                .has_rule(thread_id, "write_file")
                .await
                .expect("查规则")
        );
        assert!(
            !store
                .has_rule(thread_id, "run_command")
                .await
                .expect("查规则")
        );

        // 过期清扫：只动 overdue 的 pending，重复跑幂等。
        let overdue = store
            .create_pending(new_approval(thread_id, "run_command", -5))
            .await
            .expect("建过期审批");
        assert_eq!(
            store.list_pending(thread_id).await.expect("列表").len(),
            1,
            "已决的不在 pending 列表"
        );
        assert_eq!(store.expire_overdue(Utc::now()).await.expect("清扫"), 1);
        assert_eq!(store.expire_overdue(Utc::now()).await.expect("清扫"), 0);
        let expired = store.get(overdue.id).await.expect("读回").expect("存在");
        assert_eq!(expired.status, ApprovalStatus::Expired);
        assert_eq!(expired.decision.as_deref(), Some("timeout"));

        // 清理：级联删掉审批与规则。
        sqlx::query("delete from threads where id = $1")
            .bind(thread_id.as_uuid())
            .execute(&pool)
            .await
            .expect("清理测试数据");
        pool.close().await;
    }
}

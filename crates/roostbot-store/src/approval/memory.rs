//! 内存实现：契约测试与本地无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：
//! - 同一 `item_id` 最多一条 `pending`（内存里用一次遍历等价于部分唯一索引）；
//! - `decide` 是 CAS：只有 `pending` 且 `expires_at` 未过的行能改；
//! - `expire_overdue` 幂等，重复跑不改已经 `expired` 的行；
//! - 规则按 `(thread_id, tool)` 去重。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_core::ThreadId;
use uuid::Uuid;

use crate::approval::{
    Approval, ApprovalDecision, ApprovalStatus, ApprovalStore, ApprovalStoreError, NewApproval,
    now_rfc3339, rfc3339,
};

#[derive(Debug, Default)]
pub struct MemoryApprovalStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    approvals: HashMap<Uuid, Approval>,
    /// `(thread_id, tool)`；`approve_always` 的落点。
    rules: HashSet<(ThreadId, String)>,
}

impl MemoryApprovalStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("审批存储锁未被毒化")
    }
}

#[async_trait]
impl ApprovalStore for MemoryApprovalStore {
    async fn create_pending(&self, new: NewApproval) -> Result<Approval, ApprovalStoreError> {
        let mut inner = self.lock();
        // 同 id 重复创建按幂等处理：gate 重试同一请求时不该 500。
        if let Some(existing) = inner.approvals.get(&new.id) {
            return Ok(existing.clone());
        }
        if inner.approvals.values().any(|approval| {
            approval.item_id == new.item_id && approval.status == ApprovalStatus::Pending
        }) {
            return Err(ApprovalStoreError::Conflict(format!(
                "item {} 已有一条待决审批",
                new.item_id
            )));
        }
        let approval = Approval {
            id: new.id,
            thread_id: new.thread_id,
            run_id: new.run_id,
            turn_id: new.turn_id,
            item_id: new.item_id,
            tool: new.tool,
            action_kind: new.action_kind,
            tool_call_id: new.tool_call_id,
            arguments: new.arguments,
            risk: new.risk,
            status: ApprovalStatus::Pending,
            decision: None,
            decision_message: None,
            decided_by: None,
            decided_at: None,
            expires_at: rfc3339(new.expires_at),
            created_at: now_rfc3339(),
            attempt_id: None,
        };
        inner.approvals.insert(approval.id, approval.clone());
        Ok(approval)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Approval>, ApprovalStoreError> {
        Ok(self.lock().approvals.get(&id).cloned())
    }

    async fn list_pending(&self, thread_id: ThreadId) -> Result<Vec<Approval>, ApprovalStoreError> {
        let inner = self.lock();
        let mut pending: Vec<Approval> = inner
            .approvals
            .values()
            .filter(|approval| {
                approval.thread_id == thread_id && approval.status == ApprovalStatus::Pending
            })
            .cloned()
            .collect();
        pending.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(pending)
    }

    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        by: &str,
        message: Option<&str>,
    ) -> Result<bool, ApprovalStoreError> {
        let mut inner = self.lock();
        let approval = inner
            .approvals
            .get_mut(&id)
            .ok_or(ApprovalStoreError::NotFound(id))?;
        // CAS：只有 pending 且未过期能改。与 Postgres 的
        // `where status = 'pending' and expires_at > now()` 同一语义。
        if approval.status != ApprovalStatus::Pending || approval.expires_at <= now_rfc3339() {
            return Ok(false);
        }
        approval.status = decision.status();
        approval.decision = Some(decision.as_str().to_owned());
        approval.decision_message = message.map(ToOwned::to_owned);
        approval.decided_by = Some(by.to_owned());
        approval.decided_at = Some(now_rfc3339());
        Ok(true)
    }

    async fn expire_overdue(&self, now: DateTime<Utc>) -> Result<usize, ApprovalStoreError> {
        let now = rfc3339(now);
        let mut expired = 0usize;
        for approval in self.lock().approvals.values_mut() {
            if approval.status == ApprovalStatus::Pending && approval.expires_at <= now {
                approval.status = ApprovalStatus::Expired;
                approval.decision = Some("timeout".to_owned());
                approval.decided_at = Some(now.clone());
                expired += 1;
            }
        }
        Ok(expired)
    }

    async fn add_rule(
        &self,
        thread_id: ThreadId,
        tool: &str,
        _by: &str,
    ) -> Result<(), ApprovalStoreError> {
        self.lock().rules.insert((thread_id, tool.to_owned()));
        Ok(())
    }

    async fn has_rule(&self, thread_id: ThreadId, tool: &str) -> Result<bool, ApprovalStoreError> {
        Ok(self.lock().rules.contains(&(thread_id, tool.to_owned())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::{ItemId, RunId, TurnId};

    fn new_approval(thread_id: ThreadId, tool: &str, expires_in_secs: i64) -> NewApproval {
        NewApproval {
            id: Uuid::now_v7(),
            thread_id,
            run_id: RunId::now(),
            turn_id: TurnId::now(),
            item_id: ItemId::now(),
            tool: tool.to_owned(),
            action_kind: roostbot_core::ActionKind::ToolApproval,
            tool_call_id: Some("call_00_test".to_owned()),
            arguments: serde_json::json!({"path": "a.txt"}),
            risk: None,
            expires_at: Utc::now() + chrono::TimeDelta::seconds(expires_in_secs),
        }
    }

    /// CAS：只有 pending 能改；第二次作答必然失败，第一次的结论不被覆盖。
    #[tokio::test]
    async fn cas_only_pending_can_be_decided() {
        let store = MemoryApprovalStore::new();
        let thread = ThreadId::now();
        let approval = store
            .create_pending(new_approval(thread, "write_file", 60))
            .await
            .unwrap();

        assert!(
            store
                .decide(
                    approval.id,
                    ApprovalDecision::Approve,
                    "user-1",
                    Some("同意但下次注意"),
                )
                .await
                .unwrap(),
            "第一次作答应该赢"
        );
        assert!(
            !store
                .decide(approval.id, ApprovalDecision::Deny, "user-1", None)
                .await
                .unwrap(),
            "已决的审批不能再改"
        );

        let stored = store.get(approval.id).await.unwrap().unwrap();
        assert_eq!(stored.status, ApprovalStatus::Approved);
        assert_eq!(stored.decision.as_deref(), Some("approve"));
        assert_eq!(
            stored.decision_message.as_deref(),
            Some("同意但下次注意"),
            "作答理由落 decision_message（审计字段）"
        );
        assert_eq!(stored.decided_by.as_deref(), Some("user-1"));
        assert!(stored.decided_at.is_some());
    }

    /// 过期清扫：只动 overdue 的 pending，第二次跑不再计入。
    #[tokio::test]
    async fn expire_overdue_marks_expired() {
        let store = MemoryApprovalStore::new();
        let thread = ThreadId::now();
        let overdue = store
            .create_pending(new_approval(thread, "run_command", -5))
            .await
            .unwrap();
        let still_waiting = store
            .create_pending(new_approval(thread, "write_file", 60))
            .await
            .unwrap();

        let now = Utc::now();
        assert_eq!(store.expire_overdue(now).await.unwrap(), 1, "只有一条过期");
        assert_eq!(store.expire_overdue(now).await.unwrap(), 0, "幂等");

        let expired = store.get(overdue.id).await.unwrap().unwrap();
        assert_eq!(expired.status, ApprovalStatus::Expired);
        assert_eq!(expired.decision.as_deref(), Some("timeout"));
        assert!(expired.decided_at.is_some());

        let pending = store.get(still_waiting.id).await.unwrap().unwrap();
        assert_eq!(pending.status, ApprovalStatus::Pending);
        // 过期后作答必须输。
        assert!(
            !store
                .decide(overdue.id, ApprovalDecision::Approve, "user-1", None)
                .await
                .unwrap()
        );
    }

    /// 规则短路：写过的 `(thread, tool)` 命中，其它工具/线程不命中。
    #[tokio::test]
    async fn rule_short_circuits() {
        let store = MemoryApprovalStore::new();
        let thread = ThreadId::now();
        let other_thread = ThreadId::now();
        assert!(!store.has_rule(thread, "write_file").await.unwrap());

        store
            .add_rule(thread, "write_file", "user-1")
            .await
            .unwrap();
        // 幂等写入
        store
            .add_rule(thread, "write_file", "user-1")
            .await
            .unwrap();
        assert!(store.has_rule(thread, "write_file").await.unwrap());
        assert!(
            !store.has_rule(thread, "run_command").await.unwrap(),
            "规则只覆盖写过的工具"
        );
        assert!(
            !store.has_rule(other_thread, "write_file").await.unwrap(),
            "作用域是线程，不是全局"
        );
    }
}

//! 内存实现：契约测试与本地无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：
//! - `claim_due` 在**同一把锁**里完成"筛选 → 插执行记录 → 推进 next_run_at →
//!   排队 fire job"，等价于 PG 的 `for update skip locked` + 单事务；
//! - `record_failure` 的熔断是读改写在锁内完成，不会出现两个 worker 各加一次
//!   却只看到 1 的丢失更新；
//! - 触发只入队，不跑回合。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{
    Automation, AutomationExecution, AutomationFireJob, AutomationPatch, AutomationStore,
    AutomationStoreError, ClaimedAutomation, Delivery, ExecutionStatus, ExecutionTrigger,
    NewAutomation, TargetKind, next_run_for, now_rfc3339, parse_rfc3339, rfc3339,
};

#[derive(Debug, Default)]
pub struct MemoryAutomationStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    automations: HashMap<Uuid, Automation>,
    executions: HashMap<Uuid, AutomationExecution>,
    /// 待 worker 消费的 fire 任务（内存模式没有 jobs 表，用这张表模拟）。
    fires: Vec<AutomationFireJob>,
}

impl MemoryAutomationStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("自动化存储锁未被毒化")
    }

    /// 取走并清空待消费的 fire 任务（测试与本地演示用）。
    pub fn take_fires(&self) -> Vec<AutomationFireJob> {
        std::mem::take(&mut self.lock().fires)
    }

    /// 直接读当前排队的 fire 任务数量（不清空）。
    pub fn fire_count(&self) -> usize {
        self.lock().fires.len()
    }
}

#[allow(clippy::too_many_arguments)] // 内存实现没有行结构体，字段直传最直观
fn from_row_like(
    id: Uuid,
    user_id: String,
    target_kind: TargetKind,
    target_id: Uuid,
    cron: String,
    prompt: String,
    delivery: Delivery,
    enabled: bool,
    next_run_at: Option<String>,
    created_at: String,
) -> Automation {
    Automation {
        id,
        user_id,
        target_kind,
        target_id,
        cron,
        prompt,
        delivery,
        enabled,
        next_run_at,
        last_error: None,
        consecutive_failures: 0,
        created_at: created_at.clone(),
        updated_at: created_at,
    }
}

fn execution(
    id: Uuid,
    automation_id: Uuid,
    trigger: ExecutionTrigger,
    scheduled_for: DateTime<Utc>,
) -> AutomationExecution {
    AutomationExecution {
        id,
        automation_id,
        status: ExecutionStatus::Pending,
        trigger_kind: trigger,
        scheduled_for: rfc3339(scheduled_for),
        run_id: None,
        error: None,
        created_at: now_rfc3339(),
        finished_at: None,
    }
}

#[async_trait]
impl AutomationStore for MemoryAutomationStore {
    async fn create(&self, new: NewAutomation) -> Result<Automation, AutomationStoreError> {
        let automation = from_row_like(
            new.id,
            new.user_id,
            new.target_kind,
            new.target_id,
            new.cron,
            new.prompt,
            new.delivery,
            new.enabled,
            new.next_run_at.map(rfc3339),
            now_rfc3339(),
        );
        self.lock()
            .automations
            .insert(automation.id, automation.clone());
        Ok(automation)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Automation>, AutomationStoreError> {
        Ok(self.lock().automations.get(&id).cloned())
    }

    async fn list(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Automation>, AutomationStoreError> {
        let inner = self.lock();
        let mut items: Vec<Automation> = inner
            .automations
            .values()
            .filter(|automation| automation.user_id == user_id)
            .cloned()
            .collect();
        items.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        items.truncate(limit);
        Ok(items)
    }

    async fn update(
        &self,
        id: Uuid,
        user_id: &str,
        patch: AutomationPatch,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(automation) = inner.automations.get_mut(&id) else {
            return Ok(None);
        };
        if automation.user_id != user_id {
            return Ok(None);
        }

        let cron = patch.cron.unwrap_or_else(|| automation.cron.clone());
        let enabled = patch.enabled.unwrap_or(automation.enabled);
        let cron_changed = automation.cron != cron;
        let resumed = enabled && !automation.enabled;
        let missing_next = enabled && automation.next_run_at.is_none();

        automation.cron = cron;
        if let Some(prompt) = patch.prompt {
            automation.prompt = prompt;
        }
        if let Some(target_id) = patch.target_id {
            automation.target_id = target_id;
        }
        if let Some(delivery) = patch.delivery {
            automation.delivery = delivery;
        }
        automation.enabled = enabled;
        if !enabled {
            automation.next_run_at = None;
        } else if cron_changed || resumed || missing_next {
            automation.next_run_at = Some(
                next_run_for(&automation.cron, now)
                    .map_err(|err| AutomationStoreError::InvalidCron(err.to_string()))?
                    .map(rfc3339)
                    .ok_or_else(|| {
                        AutomationStoreError::InvalidCron("cron 永远不会有下一次触发".to_owned())
                    })?,
            );
        }
        automation.updated_at = rfc3339(now);
        Ok(Some(automation.clone()))
    }

    async fn delete(&self, id: Uuid, user_id: &str) -> Result<bool, AutomationStoreError> {
        let mut inner = self.lock();
        let owned = inner
            .automations
            .get(&id)
            .is_some_and(|automation| automation.user_id == user_id);
        if !owned {
            return Ok(false);
        }
        inner.automations.remove(&id);
        inner
            .executions
            .retain(|_, execution| execution.automation_id != id);
        Ok(true)
    }

    async fn set_enabled(
        &self,
        id: Uuid,
        user_id: &str,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError> {
        self.update(
            id,
            user_id,
            AutomationPatch {
                enabled: Some(enabled),
                ..AutomationPatch::default()
            },
            now,
        )
        .await
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ClaimedAutomation>, AutomationStoreError> {
        let now_text = rfc3339(now);
        let mut inner = self.lock();
        let mut due: Vec<Uuid> = inner
            .automations
            .values()
            .filter(|automation| {
                automation.enabled
                    && automation
                        .next_run_at
                        .as_deref()
                        .is_some_and(|next| next <= now_text.as_str())
            })
            .map(|automation| automation.id)
            .collect();
        due.sort_by_key(|id| {
            inner
                .automations
                .get(id)
                .and_then(|automation| automation.next_run_at.clone())
        });

        let mut claimed = Vec::new();
        for id in due.into_iter().take(limit) {
            let Some(automation) = inner.automations.get_mut(&id) else {
                continue;
            };
            let scheduled_for = automation
                .next_run_at
                .as_deref()
                .and_then(parse_rfc3339)
                .unwrap_or(now);
            let next = match next_run_for(&automation.cron, now) {
                Ok(Some(next)) => next,
                Ok(None) => {
                    automation.enabled = false;
                    automation.next_run_at = None;
                    automation.last_error = Some("cron 永远不会有下一次触发".to_owned());
                    automation.updated_at.clone_from(&now_text);
                    continue;
                }
                Err(err) => {
                    automation.enabled = false;
                    automation.next_run_at = None;
                    automation.last_error = Some(err.to_string());
                    automation.updated_at.clone_from(&now_text);
                    continue;
                }
            };
            automation.next_run_at = Some(rfc3339(next));
            automation.updated_at.clone_from(&now_text);
            let snapshot = automation.clone();

            let record = execution(
                Uuid::now_v7(),
                id,
                ExecutionTrigger::Scheduled,
                scheduled_for,
            );
            inner.executions.insert(record.id, record.clone());
            inner.fires.push(AutomationFireJob {
                automation_id: id,
                execution_id: record.id,
                manual: false,
            });
            claimed.push(ClaimedAutomation {
                automation: snapshot,
                execution: record,
            });
        }
        Ok(claimed)
    }

    async fn trigger(
        &self,
        automation_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError> {
        let mut inner = self.lock();
        if !inner.automations.contains_key(&automation_id) {
            return Err(AutomationStoreError::NotFound(automation_id));
        }
        let record = execution(Uuid::now_v7(), automation_id, ExecutionTrigger::Manual, now);
        inner.executions.insert(record.id, record.clone());
        inner.fires.push(AutomationFireJob {
            automation_id,
            execution_id: record.id,
            manual: true,
        });
        Ok(record)
    }

    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
    ) -> Result<(), AutomationStoreError> {
        let mut inner = self.lock();
        let Some(automation) = inner.automations.get_mut(&automation_id) else {
            return Err(AutomationStoreError::NotFound(automation_id));
        };
        automation.consecutive_failures = 0;
        automation.last_error = None;
        automation.updated_at = now_rfc3339();
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::Fired;
            record.run_id = Some(run_id);
            record.error = None;
            record.finished_at = Some(now_rfc3339());
        }
        Ok(())
    }

    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        max_failures: u32,
        now: DateTime<Utc>,
    ) -> Result<Automation, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(automation) = inner.automations.get_mut(&automation_id) else {
            return Err(AutomationStoreError::NotFound(automation_id));
        };
        automation.consecutive_failures = automation.consecutive_failures.saturating_add(1);
        automation.last_error = Some(error.to_owned());
        if automation.consecutive_failures >= max_failures {
            // 熔断：与 PG 的同一条 update 等价。
            automation.enabled = false;
            automation.next_run_at = None;
        }
        automation.updated_at = rfc3339(now);
        let snapshot = automation.clone();
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::Failed;
            record.error = Some(error.to_owned());
            record.finished_at = Some(rfc3339(now));
        }
        Ok(snapshot)
    }

    async fn get_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        Ok(self
            .lock()
            .executions
            .get(&execution_id)
            .filter(|record| record.automation_id == automation_id)
            .cloned())
    }

    async fn list_executions(
        &self,
        automation_id: Uuid,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError> {
        let inner = self.lock();
        let mut items: Vec<AutomationExecution> = inner
            .executions
            .values()
            .filter(|record| record.automation_id == automation_id)
            .cloned()
            .collect();
        items.sort_by(|left, right| {
            right
                .scheduled_for
                .cmp(&left.scheduled_for)
                .then_with(|| right.id.cmp(&left.id))
        });
        items.truncate(limit);
        Ok(items)
    }

    async fn list_user_executions(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError> {
        let inner = self.lock();
        let mut items: Vec<AutomationExecution> = inner
            .executions
            .values()
            .filter(|record| {
                inner
                    .automations
                    .get(&record.automation_id)
                    .is_some_and(|automation| automation.user_id == user_id)
            })
            .cloned()
            .collect();
        items.sort_by(|left, right| {
            right
                .scheduled_for
                .cmp(&left.scheduled_for)
                .then_with(|| right.id.cmp(&left.id))
        });
        items.truncate(limit);
        Ok(items)
    }

    async fn resolve_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        status: ExecutionStatus,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(None);
        };
        if record.automation_id != automation_id {
            return Ok(None);
        }
        // 已是终态：幂等返回，不把 dismissed 改成 skipped。
        if !matches!(
            record.status,
            ExecutionStatus::Skipped | ExecutionStatus::Dismissed
        ) {
            record.status = status;
            record.finished_at = Some(now_rfc3339());
        }
        Ok(Some(record.clone()))
    }

    async fn delivery_default(&self, _user_id: &str) -> Result<Delivery, AutomationStoreError> {
        // v1 只有 thread 一种投递方式；建表（PG）是为了将来加 bot 时不用改接口。
        Ok(Delivery::Thread)
    }

    async fn set_delivery_default(
        &self,
        user_id: &str,
        delivery: Delivery,
    ) -> Result<(), AutomationStoreError> {
        let mut inner = self.lock();
        for automation in inner.automations.values_mut() {
            if automation.user_id == user_id {
                automation.delivery = delivery;
                automation.updated_at = now_rfc3339();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn at(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("测试时间合法")
            .with_timezone(&Utc)
    }

    fn new_automation(id: Uuid, user: &str, cron: &str, next: DateTime<Utc>) -> NewAutomation {
        NewAutomation {
            id,
            user_id: user.to_owned(),
            target_kind: TargetKind::Thread,
            target_id: Uuid::now_v7(),
            cron: cron.to_owned(),
            prompt: "总结一下".to_owned(),
            delivery: Delivery::Thread,
            enabled: true,
            next_run_at: Some(next),
        }
    }

    #[tokio::test]
    async fn create_lists_and_deletes_by_owner() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let automation = store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();
        assert_eq!(
            automation.next_run_at.as_deref(),
            Some("2026-11-27T00:05:00.000Z")
        );

        assert_eq!(store.list("user-a", 10).await.unwrap().len(), 1);
        assert!(store.list("user-b", 10).await.unwrap().is_empty());

        let other = store.delete(id, "user-b").await.unwrap();
        assert!(!other, "别人的自动化不能删");
        assert!(store.delete(id, "user-a").await.unwrap());
        assert!(store.get(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn pause_clears_next_run_and_resume_recomputes() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();

        let paused = store
            .set_enabled(id, "user-a", false, at("2026-11-27T00:01:00Z"))
            .await
            .unwrap()
            .expect("存在");
        assert!(!paused.enabled);
        assert_eq!(paused.next_run_at, None);

        // 暂停后不再被认领。
        let claimed = store
            .claim_due(at("2026-11-27T00:06:00Z"), 10)
            .await
            .unwrap();
        assert!(claimed.is_empty());

        let resumed = store
            .set_enabled(id, "user-a", true, at("2026-11-27T00:07:00Z"))
            .await
            .unwrap()
            .expect("存在");
        assert!(resumed.enabled);
        // 00:07 之后的 */5 是 00:10。
        assert_eq!(
            resumed.next_run_at.as_deref(),
            Some("2026-11-27T00:10:00.000Z")
        );
    }

    #[tokio::test]
    async fn claim_advances_next_run_and_enqueues_one_fire() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();

        let claimed = store
            .claim_due(at("2026-11-27T00:05:00Z"), 10)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].execution.status, ExecutionStatus::Pending);
        assert_eq!(
            claimed[0].execution.trigger_kind,
            ExecutionTrigger::Scheduled
        );
        assert_eq!(
            claimed[0].execution.scheduled_for,
            "2026-11-27T00:05:00.000Z"
        );
        assert_eq!(store.fire_count(), 1);
        assert_eq!(store.take_fires().len(), 1);

        // 同一时刻再认领：next_run_at 已经推进到 00:10。
        let again = store
            .claim_due(at("2026-11-27T00:05:00Z"), 10)
            .await
            .unwrap();
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn two_concurrent_claims_only_one_wins() {
        use std::sync::Arc;

        let store = Arc::new(MemoryAutomationStore::new());
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();

        let now = at("2026-11-27T00:05:00Z");
        let first = store.clone();
        let second = store.clone();
        let (left, right) = tokio::join!(
            async move { first.claim_due(now, 10).await.unwrap() },
            async move { second.claim_due(now, 10).await.unwrap() }
        );

        assert_eq!(
            left.len() + right.len(),
            1,
            "SKIP LOCKED 语义：同一时刻只有一个 worker 认领到"
        );
        assert_eq!(store.fire_count(), 1);
    }

    #[tokio::test]
    async fn three_failures_disable_and_clear_next_run() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();

        let third = at("2026-11-27T00:05:00Z");
        let mut last = None;
        for attempt in 0..3 {
            let record = store.trigger(id, third).await.unwrap();
            last = Some(
                store
                    .record_failure(
                        id,
                        record.id,
                        "模型不可用",
                        super::super::MAX_CONSECUTIVE_FAILURES,
                        third + TimeDelta::minutes(attempt),
                    )
                    .await
                    .unwrap(),
            );
        }
        let last = last.expect("跑过三次");
        assert_eq!(last.consecutive_failures, 3);
        assert!(!last.enabled, "连续失败 3 次必须自动停用");
        assert_eq!(last.next_run_at, None);
        assert_eq!(last.last_error.as_deref(), Some("模型不可用"));

        // 熔断后不再被认领。
        let claimed = store
            .claim_due(at("2026-11-27T00:10:00Z"), 10)
            .await
            .unwrap();
        assert!(claimed.is_empty());
    }

    #[tokio::test]
    async fn success_resets_failure_count() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        let failed = store
            .record_failure(id, record.id, "暂时失败", 3, at("2026-11-27T00:05:00Z"))
            .await
            .unwrap();
        assert_eq!(failed.consecutive_failures, 1);

        store
            .record_success(id, record.id, Uuid::now_v7())
            .await
            .unwrap();
        let automation = store.get(id).await.unwrap().unwrap();
        assert_eq!(automation.consecutive_failures, 0);
        assert_eq!(automation.last_error, None);
        let executions = store.list_executions(id, 10).await.unwrap();
        assert_eq!(executions[0].status, ExecutionStatus::Fired);
        assert!(executions[0].run_id.is_some());
    }

    #[tokio::test]
    async fn resolve_execution_is_idempotent() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();

        let skipped = store
            .resolve_execution(id, record.id, ExecutionStatus::Skipped)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(skipped.status, ExecutionStatus::Skipped);
        // 再 dismiss 一次不覆盖 skip。
        let again = store
            .resolve_execution(id, record.id, ExecutionStatus::Dismissed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again.status, ExecutionStatus::Skipped);
    }

    #[tokio::test]
    async fn delivery_default_is_per_user_and_applies_to_existing() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "*/5 * * * *",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();

        assert_eq!(
            store.delivery_default("user-a").await.unwrap(),
            Delivery::Thread
        );
        store
            .set_delivery_default("user-a", Delivery::Thread)
            .await
            .unwrap();
        assert_eq!(
            store.get(id).await.unwrap().unwrap().delivery,
            Delivery::Thread
        );
    }

    #[tokio::test]
    async fn broken_cron_row_is_disabled_instead_of_spinning() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        store
            .create(new_automation(
                id,
                "user-a",
                "not a cron",
                at("2026-11-27T00:05:00Z"),
            ))
            .await
            .unwrap();
        let claimed = store
            .claim_due(at("2026-11-27T00:05:00Z"), 10)
            .await
            .unwrap();
        assert!(claimed.is_empty());
        let automation = store.get(id).await.unwrap().unwrap();
        assert!(!automation.enabled);
        assert!(automation.last_error.is_some());
    }
}

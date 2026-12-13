//! 内存实现：契约测试与本地无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：
//! - `claim_due` 在**同一把锁**里完成"筛选 → 插执行记录 → 推进 next_run_at →
//!   排队 fire job"，等价于 PG 的 `for update skip locked` + 单事务；
//! - `record_failure` 的熔断是读改写在锁内完成，不会出现两个 worker 各加一次
//!   却只看到 1 的丢失更新；
//! - 状态转换（pending → running → waiting）都是锁内 CAS；
//! - 心跳单独一张表（等价 PG 的 `heartbeat_at` 列），abandoned 清扫按它判断。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::{
    Automation, AutomationExecution, AutomationFireJob, AutomationPatch, AutomationStatus,
    AutomationStore, AutomationStoreError, ClaimedAutomation, ExecutionStatus, ExecutionTrigger,
    NewAutomation, NextRunUpdate, TriggerType, computed_next_run, now_rfc3339, parse_rfc3339,
    rfc3339,
};

#[derive(Debug, Default)]
pub struct MemoryAutomationStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    automations: HashMap<Uuid, Automation>,
    executions: HashMap<Uuid, AutomationExecution>,
    /// 未结算执行的心跳（等价 `automation_executions.heartbeat_at`）。
    heartbeats: HashMap<Uuid, String>,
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
        started_at: None,
        completed_at: None,
        run_id: None,
        error_message: None,
        skip_reason: None,
        failure_reason: None,
        delivery_result: None,
        conversation_thread_id: None,
        created_at: now_rfc3339(),
        dismissed_at: None,
    }
}

fn dedup_sort(executions: &[AutomationExecution]) -> Vec<AutomationExecution> {
    let mut items = executions.to_vec();
    items.sort_by(|left, right| {
        right
            .scheduled_for
            .cmp(&left.scheduled_for)
            .then_with(|| right.id.cmp(&left.id))
    });
    items
}

fn is_unsettled(status: ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Pending | ExecutionStatus::Waiting | ExecutionStatus::Running
    )
}

#[async_trait]
impl AutomationStore for MemoryAutomationStore {
    async fn create(&self, new: NewAutomation) -> Result<Automation, AutomationStoreError> {
        let now = now_rfc3339();
        let automation = Automation {
            id: new.id,
            user_id: new.user_id,
            name: new.name,
            description: new.description,
            trigger_type: new.trigger_type,
            cron_expression: new.cron_expression,
            timezone: new.timezone,
            trigger_config: new.trigger_config,
            next_run_at: new.next_run_at.map(rfc3339),
            last_run_at: None,
            instruction: new.instruction,
            workspace_id: new.workspace_id,
            llm_model: new.llm_model,
            bot_id: new.bot_id,
            thread_strategy: new.thread_strategy,
            conversation_thread_id: new.conversation_thread_id,
            enabled: new.enabled,
            max_failures: new.max_failures,
            consecutive_failures: 0,
            disable_reason: None,
            delivery_config: new.delivery_config,
            metadata: new.metadata,
            last_error: None,
            created_at: now.clone(),
            updated_at: now,
        };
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

        if let Some(name) = patch.name {
            automation.name = name;
        }
        if let Some(description) = patch.description {
            automation.description = Some(description);
        }
        if let Some(cron) = patch.cron_expression {
            automation.cron_expression = Some(cron);
        }
        if let Some(timezone) = patch.timezone {
            automation.timezone = timezone;
        }
        if let Some(config) = patch.trigger_config {
            automation.trigger_config = Some(config);
        }
        if let Some(instruction) = patch.instruction {
            automation.instruction = instruction;
        }
        if let Some(workspace_id) = patch.workspace_id {
            automation.workspace_id = Some(workspace_id);
        }
        if let Some(model) = patch.llm_model {
            automation.llm_model = Some(model);
        }
        if let Some(bot_id) = patch.bot_id {
            automation.bot_id = Some(bot_id);
        }
        if let Some(strategy) = patch.thread_strategy {
            automation.thread_strategy = strategy;
        }
        if let Some(thread_id) = patch.conversation_thread_id {
            automation.conversation_thread_id = Some(thread_id);
        }
        if let Some(max_failures) = patch.max_failures {
            automation.max_failures = max_failures;
        }
        if let Some(config) = patch.delivery_config {
            automation.delivery_config = Some(config);
        }
        if let Some(metadata) = patch.metadata {
            automation.metadata = Some(metadata);
        }
        if let Some(enabled) = patch.enabled {
            automation.enabled = enabled;
            if enabled {
                automation.disable_reason = None;
            } else {
                automation.next_run_at = None;
            }
        }

        match patch.next_run {
            _ if !automation.enabled => automation.next_run_at = None,
            NextRunUpdate::Clear => automation.next_run_at = None,
            NextRunUpdate::Set(at) => automation.next_run_at = Some(rfc3339(at)),
            NextRunUpdate::Recompute => {
                automation.next_run_at = computed_next_run(automation, now)
                    .map_err(|err| AutomationStoreError::InvalidCron(err.to_string()))?
                    .map(rfc3339);
            }
            NextRunUpdate::Keep => {
                // 只有 cron 会"按现在重算"：已经过期的指针不能在恢复时立刻烧一次。
                // once 的 next_run_at 是用户显式给的时间，编辑其它字段不能动它。
                if automation.enabled
                    && automation.trigger_type == TriggerType::Cron
                    && automation
                        .next_run_at
                        .as_deref()
                        .is_none_or(|next| next <= rfc3339(now).as_str())
                {
                    automation.next_run_at = computed_next_run(automation, now)
                        .map_err(|err| AutomationStoreError::InvalidCron(err.to_string()))?
                        .map(rfc3339);
                }
            }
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
                next_run: NextRunUpdate::Recompute,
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
                    && automation.trigger_type.is_scheduled()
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
            match automation.trigger_type {
                TriggerType::Once => {
                    // 一次性触发：认领即清空，之后不再有下一次。
                    automation.next_run_at = None;
                }
                TriggerType::Cron => match computed_next_run(automation, now) {
                    Ok(Some(next)) => automation.next_run_at = Some(rfc3339(next)),
                    Ok(None) => {
                        automation.enabled = false;
                        automation.next_run_at = None;
                        automation.disable_reason = Some("invalid_cron".to_owned());
                        automation.last_error = Some("cron 永远不会有下一次触发".to_owned());
                        automation.updated_at.clone_from(&now_text);
                        continue;
                    }
                    Err(err) => {
                        automation.enabled = false;
                        automation.next_run_at = None;
                        automation.disable_reason = Some("invalid_cron".to_owned());
                        automation.last_error = Some(err.to_string());
                        automation.updated_at.clone_from(&now_text);
                        continue;
                    }
                },
                TriggerType::Price => continue,
            }
            automation.updated_at.clone_from(&now_text);
            let snapshot = automation.clone();

            let record = execution(
                Uuid::now_v7(),
                id,
                ExecutionTrigger::Scheduled,
                scheduled_for,
            );
            inner.heartbeats.insert(record.id, now_text.clone());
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
        inner.heartbeats.insert(record.id, now_rfc3339());
        inner.executions.insert(record.id, record.clone());
        inner.fires.push(AutomationFireJob {
            automation_id,
            execution_id: record.id,
            manual: true,
        });
        Ok(record)
    }

    async fn open_execution(
        &self,
        automation_id: Uuid,
        trigger: ExecutionTrigger,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError> {
        let mut inner = self.lock();
        if !inner.automations.contains_key(&automation_id) {
            return Err(AutomationStoreError::NotFound(automation_id));
        }
        let record = execution(Uuid::now_v7(), automation_id, trigger, now);
        inner.heartbeats.insert(record.id, now_rfc3339());
        inner.executions.insert(record.id, record.clone());
        Ok(record)
    }

    async fn mark_running(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(false);
        };
        if record.automation_id != automation_id
            || !matches!(
                record.status,
                ExecutionStatus::Pending | ExecutionStatus::Waiting
            )
        {
            return Ok(false);
        }
        record.status = ExecutionStatus::Running;
        record.conversation_thread_id = Some(thread_id);
        record.started_at.get_or_insert_with(now_rfc3339);
        inner.heartbeats.insert(execution_id, rfc3339(now));
        Ok(true)
    }

    async fn mark_waiting(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(false);
        };
        if record.automation_id != automation_id || !is_unsettled(record.status) {
            return Ok(false);
        }
        record.status = ExecutionStatus::Waiting;
        record.conversation_thread_id = Some(thread_id);
        record.started_at.get_or_insert_with(now_rfc3339);
        inner.heartbeats.insert(execution_id, rfc3339(now));
        Ok(true)
    }

    async fn touch_execution(
        &self,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        let mut inner = self.lock();
        let unsettled = inner
            .executions
            .get(&execution_id)
            .is_some_and(|record| is_unsettled(record.status));
        if unsettled {
            inner.heartbeats.insert(execution_id, rfc3339(now));
        }
        Ok(unsettled)
    }

    async fn has_earlier_waiting_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<bool, AutomationStoreError> {
        let inner = self.lock();
        let Some(current) = inner.executions.get(&execution_id) else {
            return Ok(false);
        };
        let key = (
            current.scheduled_for.clone(),
            current.created_at.clone(),
            current.id,
        );
        Ok(inner.executions.values().any(|record| {
            record.automation_id == automation_id
                && record.status == ExecutionStatus::Waiting
                && record.id != execution_id
                && (
                    record.scheduled_for.clone(),
                    record.created_at.clone(),
                    record.id,
                ) < key
        }))
    }

    async fn settle_skipped(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        skip_reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(None);
        };
        if record.automation_id != automation_id || !is_unsettled(record.status) {
            return Ok(Some(record.clone()));
        }
        record.status = ExecutionStatus::Skipped;
        record.skip_reason = Some(skip_reason.to_owned());
        record.error_message = None;
        record.completed_at = Some(rfc3339(now));
        let snapshot = record.clone();
        inner.heartbeats.remove(&execution_id);
        Ok(Some(snapshot))
    }

    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
        thread_id: Uuid,
        delivery_result: Value,
        now: DateTime<Utc>,
    ) -> Result<(), AutomationStoreError> {
        let mut inner = self.lock();
        let Some(automation) = inner.automations.get_mut(&automation_id) else {
            return Err(AutomationStoreError::NotFound(automation_id));
        };
        automation.consecutive_failures = 0;
        automation.last_error = None;
        automation.last_run_at = Some(rfc3339(now));
        automation.updated_at = rfc3339(now);
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::Completed;
            record.run_id = Some(run_id);
            record.conversation_thread_id = Some(thread_id);
            record.delivery_result = Some(delivery_result);
            record.error_message = None;
            record.skip_reason = None;
            record.failure_reason = None;
            record.started_at.get_or_insert_with(|| rfc3339(now));
            record.completed_at = Some(rfc3339(now));
        }
        inner.heartbeats.remove(&execution_id);
        Ok(())
    }

    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        failure_reason: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(automation) = inner.automations.get_mut(&automation_id) else {
            return Ok(None);
        };
        automation.consecutive_failures = automation.consecutive_failures.saturating_add(1);
        automation.last_error = Some(error.to_owned());
        automation.last_run_at = Some(rfc3339(now));
        if automation.consecutive_failures >= automation.max_failures {
            // 熔断：与 PG 的同一条 update 等价。
            automation.enabled = false;
            automation.next_run_at = None;
            automation.disable_reason = Some("max_failures".to_owned());
        }
        automation.updated_at = rfc3339(now);
        let snapshot = automation.clone();
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::Failed;
            record.error_message = Some(error.to_owned());
            record.failure_reason = Some(failure_reason.to_owned());
            record.skip_reason = None;
            record.completed_at = Some(rfc3339(now));
        }
        inner.heartbeats.remove(&execution_id);
        Ok(Some(snapshot))
    }

    async fn set_conversation_thread(
        &self,
        automation_id: Uuid,
        thread_id: Uuid,
    ) -> Result<(), AutomationStoreError> {
        if let Some(automation) = self.lock().automations.get_mut(&automation_id) {
            automation.conversation_thread_id = Some(thread_id);
            automation.updated_at = now_rfc3339();
        }
        Ok(())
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
        let items: Vec<AutomationExecution> = inner
            .executions
            .values()
            .filter(|record| record.automation_id == automation_id)
            .cloned()
            .collect();
        let mut items = dedup_sort(&items);
        items.truncate(limit);
        Ok(items)
    }

    async fn list_user_executions(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError> {
        let inner = self.lock();
        let items: Vec<AutomationExecution> = inner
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
        let mut items = dedup_sort(&items);
        items.truncate(limit);
        Ok(items)
    }

    async fn last_execution(
        &self,
        automation_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        Ok(self
            .list_executions(automation_id, 1)
            .await?
            .into_iter()
            .next())
    }

    async fn skip_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(None);
        };
        if record.automation_id != automation_id {
            return Ok(None);
        }
        if matches!(
            record.status,
            ExecutionStatus::Pending | ExecutionStatus::Waiting
        ) {
            record.status = ExecutionStatus::Skipped;
            record.skip_reason = Some("user".to_owned());
            record.completed_at = Some(rfc3339(now));
            let snapshot = record.clone();
            inner.heartbeats.remove(&execution_id);
            return Ok(Some(snapshot));
        }
        Ok(Some(record.clone()))
    }

    async fn dismiss_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return Ok(None);
        };
        if record.automation_id != automation_id {
            return Ok(None);
        }
        record.dismissed_at.get_or_insert_with(|| rfc3339(now));
        if matches!(
            record.status,
            ExecutionStatus::Pending | ExecutionStatus::Waiting
        ) {
            record.status = ExecutionStatus::Skipped;
            record.skip_reason = Some("user".to_owned());
            record.completed_at = Some(rfc3339(now));
            let snapshot = record.clone();
            inner.heartbeats.remove(&execution_id);
            return Ok(Some(snapshot));
        }
        Ok(Some(record.clone()))
    }

    async fn settle_abandoned(
        &self,
        now: DateTime<Utc>,
        idle: TimeDelta,
    ) -> Result<Vec<(Uuid, Uuid)>, AutomationStoreError> {
        let mut inner = self.lock();
        let cutoff = rfc3339(now - idle);
        let now_text = rfc3339(now);
        let abandoned: Vec<Uuid> = inner
            .executions
            .values()
            .filter(|record| {
                is_unsettled(record.status)
                    && inner
                        .heartbeats
                        .get(&record.id)
                        .is_none_or(|beat| beat.as_str() < cutoff.as_str())
            })
            .map(|record| record.id)
            .collect();
        let mut settled = Vec::new();
        for execution_id in abandoned {
            let Some(record) = inner.executions.get_mut(&execution_id) else {
                continue;
            };
            record.status = ExecutionStatus::Failed;
            record.failure_reason = Some("interrupted".to_owned());
            record.error_message = Some("service restarted before the run was settled".to_owned());
            record.completed_at = Some(now_text.clone());
            settled.push((record.automation_id, execution_id));
        }
        for (_, execution_id) in &settled {
            inner.heartbeats.remove(execution_id);
        }
        Ok(settled)
    }
}

/// 供测试断言响应状态派生（不依赖 HTTP 层）。
#[must_use]
pub fn status_of(automation: &Automation) -> AutomationStatus {
    automation.status()
}

#[cfg(test)]
mod tests {
    use super::super::ThreadStrategy;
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
            name: "复盘".to_owned(),
            description: None,
            trigger_type: TriggerType::Cron,
            cron_expression: Some(cron.to_owned()),
            timezone: "UTC".to_owned(),
            trigger_config: None,
            next_run_at: Some(next),
            instruction: "总结一下".to_owned(),
            workspace_id: Some(Uuid::now_v7()),
            llm_model: None,
            bot_id: None,
            thread_strategy: ThreadStrategy::New,
            conversation_thread_id: None,
            enabled: true,
            max_failures: 3,
            delivery_config: None,
            metadata: None,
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
        assert_eq!(automation.status(), AutomationStatus::Active);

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
        assert_eq!(paused.status(), AutomationStatus::Paused);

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

        let again = store
            .claim_due(at("2026-11-27T00:05:00Z"), 10)
            .await
            .unwrap();
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn once_clears_next_run_after_claim() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let mut new = new_automation(id, "user-a", "0 9 * * *", at("2026-11-27T09:00:00Z"));
        new.trigger_type = TriggerType::Once;
        store.create(new).await.unwrap();

        let claimed = store
            .claim_due(at("2026-11-27T09:00:00Z"), 10)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        let automation = store.get(id).await.unwrap().unwrap();
        assert_eq!(automation.next_run_at, None, "once 触发后必须置 NULL");
        // 再也不会被认领。
        assert!(
            store
                .claim_due(at("2026-11-28T09:00:00Z"), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn price_rows_are_never_claimed() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let mut new = new_automation(id, "user-a", "", at("2026-11-27T09:00:00Z"));
        new.trigger_type = TriggerType::Price;
        new.next_run_at = Some(at("2026-11-27T09:00:00Z")); // 故意给一个指针
        new.trigger_config = Some(serde_json::json!({"symbol": "AAPL"}));
        store.create(new).await.unwrap();
        assert!(
            store
                .claim_due(at("2026-11-28T09:00:00Z"), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn circuit_breaker_uses_row_max_failures_and_sets_disable_reason() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let mut new = new_automation(id, "user-a", "*/5 * * * *", at("2026-11-27T00:05:00Z"));
        new.max_failures = 2;
        store.create(new).await.unwrap();

        let first = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        store
            .record_failure(
                id,
                first.id,
                "模型不可用",
                "server_error",
                at("2026-11-27T00:05:01Z"),
            )
            .await
            .unwrap();
        let second = store.trigger(id, at("2026-11-27T00:05:02Z")).await.unwrap();
        let automation = store
            .record_failure(
                id,
                second.id,
                "模型不可用",
                "server_error",
                at("2026-11-27T00:05:03Z"),
            )
            .await
            .unwrap()
            .expect("存在");

        assert!(!automation.enabled, "连续失败 2 次必须自动停用");
        assert_eq!(automation.disable_reason.as_deref(), Some("max_failures"));
        assert_eq!(automation.next_run_at, None);
        assert_eq!(automation.status(), AutomationStatus::Disabled);
        let executions = store.list_executions(id, 10).await.unwrap();
        assert_eq!(
            executions[0].failure_reason.as_deref(),
            Some("server_error")
        );
    }

    #[tokio::test]
    async fn resume_clears_disable_reason_and_recomputes() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let mut new = new_automation(id, "user-a", "*/5 * * * *", at("2026-11-27T00:05:00Z"));
        new.max_failures = 1;
        store.create(new).await.unwrap();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        store
            .record_failure(
                id,
                record.id,
                "坏了",
                "server_error",
                at("2026-11-27T00:05:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .get(id)
                .await
                .unwrap()
                .unwrap()
                .disable_reason
                .as_deref(),
            Some("max_failures")
        );

        let resumed = store
            .set_enabled(id, "user-a", true, at("2026-11-27T00:07:00Z"))
            .await
            .unwrap()
            .unwrap();
        assert!(resumed.enabled);
        assert_eq!(resumed.disable_reason, None);
        assert_eq!(
            resumed.next_run_at.as_deref(),
            Some("2026-11-27T00:10:00.000Z")
        );
    }

    #[tokio::test]
    async fn earlier_waiting_is_detected_for_skip() {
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
        let thread_id = Uuid::now_v7();
        let first = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        let second = store.trigger(id, at("2026-11-27T00:05:01Z")).await.unwrap();
        assert!(
            store
                .mark_waiting(id, first.id, thread_id, at("2026-11-27T00:05:02Z"))
                .await
                .unwrap()
        );
        assert!(
            store
                .has_earlier_waiting_execution(id, second.id)
                .await
                .unwrap(),
            "second 前面有一个更早的 waiting first"
        );
        assert!(
            !store
                .has_earlier_waiting_execution(id, first.id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn waiting_resumes_and_marks_running() {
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
        let thread_id = Uuid::now_v7();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        store
            .mark_waiting(id, record.id, thread_id, at("2026-11-27T00:05:01Z"))
            .await
            .unwrap();
        assert_eq!(
            store
                .get_execution(id, record.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Waiting
        );
        assert!(
            store
                .mark_running(id, record.id, thread_id, at("2026-11-27T00:05:02Z"))
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .get_execution(id, record.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Running
        );
    }

    #[tokio::test]
    async fn abandoned_execution_is_settled_interrupted() {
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
        let thread_id = Uuid::now_v7();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        store
            .mark_waiting(id, record.id, thread_id, at("2026-11-27T00:05:00Z"))
            .await
            .unwrap();
        // 心跳是 00:05，10 分钟后清扫。
        let settled = store
            .settle_abandoned(at("2026-11-27T00:15:00Z"), TimeDelta::minutes(5))
            .await
            .unwrap();
        assert_eq!(settled, vec![(id, record.id)]);
        let execution = store.get_execution(id, record.id).await.unwrap().unwrap();
        assert_eq!(execution.status, ExecutionStatus::Failed);
        assert_eq!(execution.failure_reason.as_deref(), Some("interrupted"));
    }

    #[tokio::test]
    async fn settle_skipped_stops_resume() {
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
        let thread_id = Uuid::now_v7();
        let record = store.trigger(id, at("2026-11-27T00:05:00Z")).await.unwrap();
        store
            .mark_waiting(id, record.id, thread_id, at("2026-11-27T00:05:01Z"))
            .await
            .unwrap();
        let skipped = store
            .settle_skipped(id, record.id, "thread_busy", at("2026-11-27T00:05:02Z"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(skipped.status, ExecutionStatus::Skipped);
        assert_eq!(skipped.skip_reason.as_deref(), Some("thread_busy"));
        assert!(
            !store
                .mark_running(id, record.id, thread_id, at("2026-11-27T00:05:03Z"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn cron_next_run_uses_automation_timezone() {
        let store = MemoryAutomationStore::new();
        let id = Uuid::now_v7();
        let mut new = new_automation(id, "user-a", "0 9 * * *", at("2026-11-27T14:00:00Z"));
        new.timezone = "America/New_York".to_owned();
        store.create(new).await.unwrap();
        let claimed = store
            .claim_due(at("2026-11-27T14:00:00Z"), 10)
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        // 纽约 11-27 09:00（EST，UTC-5）→ 11-28 09:00 EST = 14:00 UTC。
        assert_eq!(
            claimed[0].automation.next_run_at.as_deref(),
            Some("2026-11-28T14:00:00.000Z")
        );
    }
}

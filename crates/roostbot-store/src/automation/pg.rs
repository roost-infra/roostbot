//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! CAS、`for update skip locked`、熔断的同一条 update 都在 SQL 里
//! （见 `AutomationRepo`），这里只负责：
//! - 在事务里用 Rust 计算下一条 cron 时刻（带 IANA 时区）；
//! - 把行映射成枚举；
//! - 把错误翻成 [`AutomationStoreError`]。

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use roostbot_db::{
    AutomationRepo, AutomationRow, AutomationUpdateRow, ExecutionRow, NewAutomationRow,
    NewExecutionRow,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Automation, AutomationExecution, AutomationPatch, AutomationStore, AutomationStoreError,
    ClaimedAutomation, ExecutionStatus, ExecutionTrigger, NewAutomation, NextRunUpdate,
    ThreadStrategy, TriggerType, computed_next_run, next_run_in_timezone, parse_rfc3339,
};

#[derive(Debug, Clone)]
pub struct PgAutomationStore {
    pool: PgPool,
}

impl PgAutomationStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn limit_to_i64(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn automation_from_row(row: AutomationRow) -> Result<Automation, AutomationStoreError> {
    Ok(Automation {
        id: row.id,
        user_id: row.user_id,
        name: row.name,
        description: row.description,
        trigger_type: TriggerType::parse(&row.trigger_type).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!("未知 trigger_type: {}", row.trigger_type))
        })?,
        cron_expression: row.cron_expression,
        timezone: row.timezone,
        trigger_config: row.trigger_config,
        next_run_at: row.next_run_at,
        last_run_at: row.last_run_at,
        instruction: row.instruction,
        workspace_id: row.workspace_id,
        llm_model: row.llm_model,
        bot_id: row.bot_id,
        thread_strategy: ThreadStrategy::parse(&row.thread_strategy).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!(
                "未知 thread_strategy: {}",
                row.thread_strategy
            ))
        })?,
        conversation_thread_id: row.conversation_thread_id,
        enabled: row.enabled,
        max_failures: u32::try_from(row.max_failures).unwrap_or(3),
        consecutive_failures: u32::try_from(row.consecutive_failures).unwrap_or(0),
        disable_reason: row.disable_reason,
        delivery_config: row.delivery_config,
        metadata: row.metadata,
        last_error: row.last_error,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn execution_from_row(row: ExecutionRow) -> Result<AutomationExecution, AutomationStoreError> {
    Ok(AutomationExecution {
        id: row.id,
        automation_id: row.automation_id,
        status: ExecutionStatus::parse(&row.status).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!("未知执行状态: {}", row.status))
        })?,
        trigger_kind: ExecutionTrigger::parse(&row.trigger_kind).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!("未知触发来源: {}", row.trigger_kind))
        })?,
        scheduled_for: row.scheduled_for,
        started_at: row.started_at,
        completed_at: row.completed_at,
        run_id: row.run_id,
        error_message: row.error_message,
        skip_reason: row.skip_reason,
        failure_reason: row.failure_reason,
        delivery_result: row.delivery_result,
        conversation_thread_id: row.conversation_thread_id,
        created_at: row.created_at,
        dismissed_at: row.dismissed_at,
    })
}

fn apply_patch(automation: &mut Automation, patch: &AutomationPatch) {
    if let Some(name) = &patch.name {
        automation.name.clone_from(name);
    }
    if let Some(description) = &patch.description {
        automation.description = Some(description.clone());
    }
    if let Some(cron) = &patch.cron_expression {
        automation.cron_expression = Some(cron.clone());
    }
    if let Some(timezone) = &patch.timezone {
        automation.timezone.clone_from(timezone);
    }
    if let Some(config) = &patch.trigger_config {
        automation.trigger_config = Some(config.clone());
    }
    if let Some(instruction) = &patch.instruction {
        automation.instruction.clone_from(instruction);
    }
    if let Some(workspace_id) = patch.workspace_id {
        automation.workspace_id = Some(workspace_id);
    }
    if let Some(model) = &patch.llm_model {
        automation.llm_model = Some(model.clone());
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
    if let Some(config) = &patch.delivery_config {
        automation.delivery_config = Some(config.clone());
    }
    if let Some(metadata) = &patch.metadata {
        automation.metadata = Some(metadata.clone());
    }
    if let Some(enabled) = patch.enabled {
        automation.enabled = enabled;
        if enabled {
            automation.disable_reason = None;
        }
    }
}

#[async_trait]
impl AutomationStore for PgAutomationStore {
    async fn create(&self, new: NewAutomation) -> Result<Automation, AutomationStoreError> {
        let row = AutomationRepo::create(
            &self.pool,
            &NewAutomationRow {
                id: new.id,
                user_id: new.user_id,
                name: new.name,
                description: new.description,
                trigger_type: new.trigger_type.as_str().to_owned(),
                cron_expression: new.cron_expression,
                timezone: new.timezone,
                trigger_config: new.trigger_config,
                next_run_at: new.next_run_at,
                instruction: new.instruction,
                workspace_id: new.workspace_id,
                llm_model: new.llm_model,
                bot_id: new.bot_id,
                thread_strategy: new.thread_strategy.as_str().to_owned(),
                conversation_thread_id: new.conversation_thread_id,
                enabled: new.enabled,
                max_failures: i32::try_from(new.max_failures).unwrap_or(3),
                delivery_config: new.delivery_config,
                metadata: new.metadata,
            },
        )
        .await
        .map_err(|err| AutomationStoreError::unavailable(&err))?;
        automation_from_row(row)
    }

    async fn get(&self, id: Uuid) -> Result<Option<Automation>, AutomationStoreError> {
        AutomationRepo::get(&self.pool, id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(automation_from_row)
            .transpose()
    }

    async fn list(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Automation>, AutomationStoreError> {
        AutomationRepo::list_by_user(&self.pool, user_id, limit_to_i64(limit))
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .into_iter()
            .map(automation_from_row)
            .collect()
    }

    async fn update(
        &self,
        id: Uuid,
        user_id: &str,
        patch: AutomationPatch,
        now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError> {
        let Some(current) = AutomationRepo::get(&self.pool, id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
        else {
            return Ok(None);
        };
        if current.user_id != user_id {
            return Ok(None);
        }
        let mut candidate = automation_from_row(current)?;
        apply_patch(&mut candidate, &patch);
        let next_run_at =
            if candidate.enabled {
                match patch.next_run {
                    NextRunUpdate::Keep => {
                        if candidate.next_run_at.is_none()
                            && candidate.trigger_type == TriggerType::Cron
                        {
                            Some(computed_next_run(&candidate, now).map_err(|err| {
                                AutomationStoreError::InvalidCron(err.to_string())
                            })?)
                        } else {
                            None
                        }
                    }
                    NextRunUpdate::Clear => Some(None),
                    NextRunUpdate::Set(at) => Some(Some(at)),
                    NextRunUpdate::Recompute => Some(
                        computed_next_run(&candidate, now)
                            .map_err(|err| AutomationStoreError::InvalidCron(err.to_string()))?,
                    ),
                }
            } else {
                Some(None)
            };

        let row = AutomationRepo::update(
            &self.pool,
            id,
            user_id,
            &AutomationUpdateRow {
                name: patch.name,
                description: patch.description,
                cron_expression: patch.cron_expression,
                timezone: patch.timezone,
                trigger_config: patch.trigger_config,
                instruction: patch.instruction,
                workspace_id: patch.workspace_id,
                llm_model: patch.llm_model,
                bot_id: patch.bot_id,
                thread_strategy: patch.thread_strategy.map(|value| value.as_str().to_owned()),
                conversation_thread_id: patch.conversation_thread_id,
                enabled: patch.enabled,
                max_failures: patch
                    .max_failures
                    .map(|value| i32::try_from(value).unwrap_or(3)),
                delivery_config: patch.delivery_config,
                metadata: patch.metadata,
                next_run_at,
            },
        )
        .await
        .map_err(|err| AutomationStoreError::unavailable(&err))?;
        row.map(automation_from_row).transpose()
    }

    async fn delete(&self, id: Uuid, user_id: &str) -> Result<bool, AutomationStoreError> {
        AutomationRepo::delete(&self.pool, id, user_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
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
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        let rows = AutomationRepo::due_for_update(&mut tx, now, limit_to_i64(limit))
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;

        let mut claimed = Vec::with_capacity(rows.len());
        for row in rows {
            let automation_id = row.id;
            let trigger_type = TriggerType::parse(&row.trigger_type).unwrap_or(TriggerType::Cron);
            let scheduled_for = row
                .next_run_at
                .as_deref()
                .and_then(parse_rfc3339)
                .unwrap_or(now);
            let mut automation = automation_from_row(row)?;

            match trigger_type {
                TriggerType::Once => {
                    // 一次性触发：认领即清空。
                    AutomationRepo::set_next_run(&mut tx, automation_id, None)
                        .await
                        .map_err(|err| AutomationStoreError::unavailable(&err))?;
                    automation.next_run_at = None;
                }
                TriggerType::Cron => {
                    let next = next_run_in_timezone(
                        automation.cron_expression.as_deref().unwrap_or_default(),
                        &automation.timezone,
                        now,
                    );
                    match next {
                        Ok(Some(next)) => {
                            AutomationRepo::set_next_run(&mut tx, automation_id, Some(next))
                                .await
                                .map_err(|err| AutomationStoreError::unavailable(&err))?;
                            automation.next_run_at = Some(super::rfc3339(next));
                        }
                        Ok(None) => {
                            AutomationRepo::disable_broken(
                                &mut tx,
                                automation_id,
                                "invalid_cron",
                                "cron 永远不会有下一次触发",
                            )
                            .await
                            .map_err(|err| AutomationStoreError::unavailable(&err))?;
                            continue;
                        }
                        Err(err) => {
                            AutomationRepo::disable_broken(
                                &mut tx,
                                automation_id,
                                "invalid_cron",
                                &err.to_string(),
                            )
                            .await
                            .map_err(|err| AutomationStoreError::unavailable(&err))?;
                            continue;
                        }
                    }
                }
                TriggerType::Price => continue,
            }

            let new_execution = NewExecutionRow {
                id: Uuid::now_v7(),
                automation_id,
                status: ExecutionStatus::Pending.as_str().to_owned(),
                trigger_kind: ExecutionTrigger::Scheduled.as_str().to_owned(),
                scheduled_for,
            };
            let execution = AutomationRepo::insert_execution(&mut tx, &new_execution)
                .await
                .map_err(|err| AutomationStoreError::unavailable(&err))?;
            AutomationRepo::enqueue_fire(&mut tx, automation_id, new_execution.id, false)
                .await
                .map_err(|err| AutomationStoreError::unavailable(&err))?;
            claimed.push(ClaimedAutomation {
                automation,
                execution: execution_from_row(execution)?,
            });
        }
        tx.commit()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        Ok(claimed)
    }

    async fn trigger(
        &self,
        automation_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError> {
        if AutomationRepo::get(&self.pool, automation_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .is_none()
        {
            return Err(AutomationStoreError::NotFound(automation_id));
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        let new_execution = NewExecutionRow {
            id: Uuid::now_v7(),
            automation_id,
            status: ExecutionStatus::Pending.as_str().to_owned(),
            trigger_kind: ExecutionTrigger::Manual.as_str().to_owned(),
            scheduled_for: now,
        };
        let execution = AutomationRepo::insert_execution(&mut tx, &new_execution)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        AutomationRepo::enqueue_fire(&mut tx, automation_id, new_execution.id, true)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        tx.commit()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        execution_from_row(execution)
    }

    async fn open_execution(
        &self,
        automation_id: Uuid,
        trigger: ExecutionTrigger,
        now: DateTime<Utc>,
    ) -> Result<AutomationExecution, AutomationStoreError> {
        if AutomationRepo::get(&self.pool, automation_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .is_none()
        {
            return Err(AutomationStoreError::NotFound(automation_id));
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        let new_execution = NewExecutionRow {
            id: Uuid::now_v7(),
            automation_id,
            status: ExecutionStatus::Pending.as_str().to_owned(),
            trigger_kind: trigger.as_str().to_owned(),
            scheduled_for: now,
        };
        let execution = AutomationRepo::insert_execution(&mut tx, &new_execution)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        tx.commit()
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        execution_from_row(execution)
    }

    async fn mark_running(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        AutomationRepo::mark_running(&self.pool, automation_id, execution_id, thread_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn mark_waiting(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        AutomationRepo::mark_waiting(&self.pool, automation_id, execution_id, thread_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn touch_execution(
        &self,
        execution_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<bool, AutomationStoreError> {
        AutomationRepo::touch_execution(&self.pool, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn has_earlier_waiting_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<bool, AutomationStoreError> {
        AutomationRepo::has_earlier_waiting_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn settle_skipped(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        skip_reason: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::settle_skipped(&self.pool, automation_id, execution_id, skip_reason)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
        thread_id: Uuid,
        delivery_result: Value,
        _now: DateTime<Utc>,
    ) -> Result<(), AutomationStoreError> {
        AutomationRepo::record_success(
            &self.pool,
            automation_id,
            execution_id,
            run_id,
            thread_id,
            &delivery_result,
        )
        .await
        .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        failure_reason: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<Automation>, AutomationStoreError> {
        AutomationRepo::record_failure(
            &self.pool,
            automation_id,
            execution_id,
            error,
            failure_reason,
        )
        .await
        .map_err(|err| AutomationStoreError::unavailable(&err))?
        .map(automation_from_row)
        .transpose()
    }

    async fn set_conversation_thread(
        &self,
        automation_id: Uuid,
        thread_id: Uuid,
    ) -> Result<(), AutomationStoreError> {
        AutomationRepo::set_conversation_thread(&self.pool, automation_id, thread_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn get_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::get_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn list_executions(
        &self,
        automation_id: Uuid,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::list_executions(&self.pool, automation_id, limit_to_i64(limit))
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .into_iter()
            .map(execution_from_row)
            .collect()
    }

    async fn list_user_executions(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::list_user_executions(&self.pool, user_id, limit_to_i64(limit))
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .into_iter()
            .map(execution_from_row)
            .collect()
    }

    async fn last_execution(
        &self,
        automation_id: Uuid,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::last_execution(&self.pool, automation_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn skip_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        if let Some(row) = AutomationRepo::skip_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
        {
            return execution_from_row(row).map(Some);
        }
        AutomationRepo::get_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn dismiss_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        AutomationRepo::dismiss_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn settle_abandoned(
        &self,
        now: DateTime<Utc>,
        idle: TimeDelta,
    ) -> Result<Vec<(Uuid, Uuid)>, AutomationStoreError> {
        AutomationRepo::settle_abandoned(&self.pool, now, idle)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }
}

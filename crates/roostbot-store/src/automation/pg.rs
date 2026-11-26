//! Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! CAS、`for update skip locked`、熔断的同一条 update 都在 SQL 里
//! （见 `AutomationRepo`），这里只负责：
//! - 在事务里用 Rust 计算下一条 cron 时刻；
//! - 把行映射成枚举；
//! - 把错误翻成 [`AutomationStoreError`]。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_db::{
    AutomationRepo, AutomationRow, AutomationUpdateRow, ExecutionRow, NewAutomationRow,
    NewExecutionRow, NextRunUpdate,
};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    Automation, AutomationExecution, AutomationPatch, AutomationStore, AutomationStoreError,
    ClaimedAutomation, Delivery, ExecutionStatus, ExecutionTrigger, NewAutomation, TargetKind,
    next_run_for, parse_rfc3339,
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
        target_kind: TargetKind::parse(&row.target_kind).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!("未知 target_kind: {}", row.target_kind))
        })?,
        target_id: row.target_id,
        cron: row.cron,
        prompt: row.prompt,
        delivery: Delivery::parse(&row.delivery).ok_or_else(|| {
            AutomationStoreError::Unavailable(format!("未知 delivery: {}", row.delivery))
        })?,
        enabled: row.enabled,
        next_run_at: row.next_run_at,
        last_error: row.last_error,
        consecutive_failures: u32::try_from(row.consecutive_failures).unwrap_or(0),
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
        run_id: row.run_id,
        error: row.error,
        created_at: row.created_at,
        finished_at: row.finished_at,
    })
}

fn cron_error(err: &super::CronError) -> AutomationStoreError {
    AutomationStoreError::InvalidCron(err.to_string())
}

#[async_trait]
impl AutomationStore for PgAutomationStore {
    async fn create(&self, new: NewAutomation) -> Result<Automation, AutomationStoreError> {
        let row = AutomationRepo::create(
            &self.pool,
            &NewAutomationRow {
                id: new.id,
                user_id: new.user_id,
                target_kind: new.target_kind.as_str().to_owned(),
                target_id: new.target_id,
                cron: new.cron,
                prompt: new.prompt,
                delivery: new.delivery.as_str().to_owned(),
                enabled: new.enabled,
                next_run_at: new.next_run_at,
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
        let current = automation_from_row(current)?;

        let cron = patch.cron.unwrap_or_else(|| current.cron.clone());
        let enabled = patch.enabled.unwrap_or(current.enabled);
        let cron_changed = current.cron != cron;
        let resumed = enabled && !current.enabled;
        let missing_next = enabled && current.next_run_at.is_none();

        let next_run = if !enabled {
            NextRunUpdate::Clear
        } else if cron_changed || resumed || missing_next {
            NextRunUpdate::Set(
                next_run_for(&cron, now)
                    .map_err(|err| cron_error(&err))?
                    .ok_or_else(|| {
                        AutomationStoreError::InvalidCron("cron 永远不会有下一次触发".to_owned())
                    })?,
            )
        } else {
            NextRunUpdate::Keep
        };

        let row = AutomationRepo::update(
            &self.pool,
            id,
            user_id,
            &AutomationUpdateRow {
                cron: Some(cron),
                prompt: patch.prompt,
                target_id: patch.target_id,
                delivery: patch.delivery.map(|delivery| delivery.as_str().to_owned()),
                enabled: Some(enabled),
                next_run,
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
            let cron = row.cron.clone();
            let scheduled_for = row
                .next_run_at
                .as_deref()
                .and_then(parse_rfc3339)
                .unwrap_or(now);
            match next_run_for(&cron, now) {
                Ok(Some(next)) => {
                    // 认领、推进、执行记录、job 都在同一事务：提交前锁不释放。
                    AutomationRepo::advance_next_run(&mut tx, automation_id, next)
                        .await
                        .map_err(|err| AutomationStoreError::unavailable(&err))?;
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
                        automation: automation_from_row(row)?,
                        execution: execution_from_row(execution)?,
                    });
                }
                Ok(None) => {
                    AutomationRepo::disable_broken(
                        &mut tx,
                        automation_id,
                        "cron 永远不会有下一次触发",
                    )
                    .await
                    .map_err(|err| AutomationStoreError::unavailable(&err))?;
                }
                Err(err) => {
                    AutomationRepo::disable_broken(&mut tx, automation_id, &err.to_string())
                        .await
                        .map_err(|err| AutomationStoreError::unavailable(&err))?;
                }
            }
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
        // 先确认行还在（级联删除后 FK 会报错，给调用方一个明确的 NotFound）。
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

    async fn record_success(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
    ) -> Result<(), AutomationStoreError> {
        AutomationRepo::record_success(&self.pool, automation_id, execution_id, run_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }

    async fn record_failure(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        max_failures: u32,
        _now: DateTime<Utc>,
    ) -> Result<Automation, AutomationStoreError> {
        let max_failures = i32::try_from(max_failures).unwrap_or(i32::MAX);
        AutomationRepo::record_failure(&self.pool, automation_id, execution_id, error, max_failures)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(automation_from_row)
            .transpose()?
            .ok_or(AutomationStoreError::NotFound(automation_id))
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

    async fn resolve_execution(
        &self,
        automation_id: Uuid,
        execution_id: Uuid,
        status: ExecutionStatus,
    ) -> Result<Option<AutomationExecution>, AutomationStoreError> {
        if let Some(row) = AutomationRepo::resolve_execution(
            &self.pool,
            automation_id,
            execution_id,
            status.as_str(),
        )
        .await
        .map_err(|err| AutomationStoreError::unavailable(&err))?
        {
            return execution_from_row(row).map(Some);
        }
        // CAS 没改到行：要么已经 skipped/dismissed（幂等返回），要么不存在。
        AutomationRepo::get_execution(&self.pool, automation_id, execution_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?
            .map(execution_from_row)
            .transpose()
    }

    async fn delivery_default(&self, user_id: &str) -> Result<Delivery, AutomationStoreError> {
        let raw = AutomationRepo::delivery_default(&self.pool, user_id)
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))?;
        Ok(raw
            .as_deref()
            .and_then(Delivery::parse)
            .unwrap_or(Delivery::Thread))
    }

    async fn set_delivery_default(
        &self,
        user_id: &str,
        delivery: Delivery,
    ) -> Result<(), AutomationStoreError> {
        AutomationRepo::set_delivery_default(&self.pool, user_id, delivery.as_str())
            .await
            .map_err(|err| AutomationStoreError::unavailable(&err))
    }
}

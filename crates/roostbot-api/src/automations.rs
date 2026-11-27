//! 自动化触发执行：worker 消费 `kind = automation_fire` 时调用。
//!
//! **触发与执行分离**：API 的 `POST /automations/{id}/trigger` 与调度器只写
//! `jobs`；真正的"起回合"在这里，经 [`crate::turn::start_turn`] 与
//! `POST /threads/{id}/messages` 共用同一套校验 / 准入 / 落库。
//!
//! 熔断：执行失败（起回合失败、线程忙、模型不可用…）记到自动化的
//! `consecutive_failures`；达到 [`MAX_CONSECUTIVE_FAILURES`] 时由存储层在
//! 同一条 update 里停用。**成功**会清零计数——偶发抖动不会累积成永久停用。

use async_trait::async_trait;
use chrono::Utc;
use roostbot_core::{RunId, ThreadId};
use roostbot_store::{Automation, ExecutionStatus, MAX_CONSECUTIVE_FAILURES, TargetKind};
use uuid::Uuid;

use crate::state::AppState;

/// 一次 `automation_fire` 的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireOutcome {
    /// 回合已接受。
    Fired { run_id: RunId },
    /// 起回合失败；`disabled` = 这次失败触发了熔断。
    Failed { disabled: bool },
    /// 定时触发时自动化已停用，未执行。
    Skipped,
    /// 自动化在排队期间被删除。
    Missing,
}

/// 起回合的执行器。抽成 trait 是为了测试能注入失败，不需要真模型。
#[async_trait]
pub trait AutomationExecutor: Send + Sync + std::fmt::Debug {
    /// 成功返回合 id；失败返回给 `last_error` 的原因。
    async fn execute(&self, state: &AppState, automation: &Automation) -> Result<RunId, String>;
}

/// 默认执行器：把 `prompt` 发进目标线程（v1 唯一支持的目标类型）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ThreadTurnExecutor;

#[async_trait]
impl AutomationExecutor for ThreadTurnExecutor {
    async fn execute(&self, state: &AppState, automation: &Automation) -> Result<RunId, String> {
        if automation.target_kind != TargetKind::Thread {
            return Err(format!(
                "v1 只支持 thread 目标，收到 {}",
                automation.target_kind
            ));
        }
        let started = crate::turn::start_turn_with_source(
            state,
            crate::turn::StartTurn {
                thread_id: ThreadId::from_uuid(automation.target_id),
                user_id: automation.user_id.clone(),
                prompt: automation.prompt.clone(),
                model: None,
            },
            roostbot_telemetry::RunSource::Automation,
        )
        .await
        .map_err(|err| err.to_string())?;
        Ok(started.run_id)
    }
}

/// worker 的入口：读自动化 → 执行 → 记成功/失败。
///
/// `manual` 为真时不受 `enabled` 限制（用户显式点了"立即触发"）。
pub async fn execute_fire(
    state: &AppState,
    automation_id: Uuid,
    execution_id: Option<Uuid>,
    manual: bool,
) -> Result<FireOutcome, String> {
    execute_fire_with(
        &ThreadTurnExecutor,
        state,
        automation_id,
        execution_id,
        manual,
    )
    .await
}

/// 同 [`execute_fire`]，但执行器可注入（测试用假执行器制造连续失败）。
pub async fn execute_fire_with(
    executor: &dyn AutomationExecutor,
    state: &AppState,
    automation_id: Uuid,
    execution_id: Option<Uuid>,
    manual: bool,
) -> Result<FireOutcome, String> {
    let store = state.stores.automations.clone();
    let Some(automation) = store
        .get(automation_id)
        .await
        .map_err(|err| err.to_string())?
    else {
        return Ok(FireOutcome::Missing);
    };

    if !automation.enabled && !manual {
        // 定时触发在排队期间被暂停/熔断：执行记录标 skipped，不启动回合。
        if let Some(execution_id) = execution_id {
            let _ = store
                .resolve_execution(automation_id, execution_id, ExecutionStatus::Skipped)
                .await;
        }
        return Ok(FireOutcome::Skipped);
    }

    match executor.execute(state, &automation).await {
        Ok(run_id) => {
            if let Some(execution_id) = execution_id {
                store
                    .record_success(automation_id, execution_id, run_id.as_uuid())
                    .await
                    .map_err(|err| err.to_string())?;
            }
            tracing::info!(%automation_id, %run_id, "自动化已触发回合");
            Ok(FireOutcome::Fired { run_id })
        }
        Err(error) => {
            tracing::warn!(%automation_id, %error, "自动化触发失败");
            let Some(execution_id) = execution_id else {
                // 没有执行记录时至少留下日志；正常链路不会走到。
                return Ok(FireOutcome::Failed { disabled: false });
            };
            let updated = store
                .record_failure(
                    automation_id,
                    execution_id,
                    &error,
                    MAX_CONSECUTIVE_FAILURES,
                    Utc::now(),
                )
                .await
                .map_err(|err| err.to_string())?;
            Ok(FireOutcome::Failed {
                disabled: !updated.enabled,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use roostbot_core::{Env, Settings};
    use roostbot_store::{Delivery, NewAutomation, TargetKind};
    use uuid::Uuid;

    use super::*;

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join("roostbot-automation-tests"),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct FailingExecutor;

    #[async_trait]
    impl AutomationExecutor for FailingExecutor {
        async fn execute(
            &self,
            _state: &AppState,
            _automation: &Automation,
        ) -> Result<RunId, String> {
            Err("假执行器：模型不可用".to_owned())
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct OkExecutor;

    #[async_trait]
    impl AutomationExecutor for OkExecutor {
        async fn execute(
            &self,
            _state: &AppState,
            _automation: &Automation,
        ) -> Result<RunId, String> {
            Ok(RunId::now())
        }
    }

    async fn seeded() -> (AppState, Uuid) {
        let state = AppState::new(test_settings(), None);
        let id = Uuid::now_v7();
        let now = Utc::now();
        state
            .stores
            .automations
            .create(NewAutomation {
                id,
                user_id: "user-a".to_owned(),
                target_kind: TargetKind::Thread,
                target_id: Uuid::now_v7(),
                cron: "*/5 * * * *".to_owned(),
                prompt: "总结一下".to_owned(),
                delivery: Delivery::Thread,
                enabled: true,
                next_run_at: Some(now),
            })
            .await
            .expect("建自动化");
        // 这个测试只关心熔断，不需要真实线程；执行器是假的。
        (state, id)
    }

    #[tokio::test]
    async fn three_fake_failures_disable_the_automation() {
        let (state, id) = seeded().await;
        for attempt in 1..=3 {
            let execution = state
                .stores
                .automations
                .trigger(id, Utc::now())
                .await
                .expect("手动触发");
            let outcome = execute_fire_with(&FailingExecutor, &state, id, Some(execution.id), true)
                .await
                .expect("记录失败不应返回 Err");
            assert_eq!(
                outcome,
                FireOutcome::Failed {
                    disabled: attempt == 3
                },
                "第 {attempt} 次失败"
            );
        }

        let automation = state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .expect("存在");
        assert!(!automation.enabled, "连续失败 3 次必须自动停用");
        assert_eq!(automation.next_run_at, None);
        assert_eq!(
            automation.last_error.as_deref(),
            Some("假执行器：模型不可用")
        );
    }

    #[tokio::test]
    async fn success_clears_last_error() {
        let (state, id) = seeded().await;
        let execution = state
            .stores
            .automations
            .trigger(id, Utc::now())
            .await
            .expect("手动触发");
        let outcome = execute_fire_with(&OkExecutor, &state, id, Some(execution.id), true)
            .await
            .expect("执行");
        assert!(matches!(outcome, FireOutcome::Fired { .. }));
        let automation = state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .expect("存在");
        assert_eq!(automation.consecutive_failures, 0);
        assert_eq!(automation.last_error, None);
    }
}

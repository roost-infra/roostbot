//! 自动化触发执行：worker 消费 `kind = automation_fire` 时调用。
//!
//! **触发与执行分离**：API 的 `POST /automations/{id}/trigger` 与调度器只写
//! `jobs`；真正的"起回合"在这里，经 [`crate::turn::start_turn`] 与
//! `POST /threads/{id}/messages` 共用同一套校验 / 准入 / 落库。
//!
//! ## 线程策略（对齐 dsalpha `_Place`）
//!
//! - `new`（默认）：每次触发新建一条线程，标题 `名称 — 当地日期`，
//!   `settings.metadata.origin = {type:"automation", id, name}`，`bot_id` 存在时
//!   线程直接带该身份；
//! - `continue`：复用 `conversation_thread_id`；没有就建一条并 pin 回自动化。
//!   pin 的线程不存在 / 不属于该用户 / 不在该工作区 → 当作没有，重建并重新 pin。
//!
//! ## 线程忙与 waiting
//!
//! 目标线程有 running 回合时**不**报 409：执行记录进 `waiting`，worker 的
//! `automation_fire` job 每 5 秒重排一次；线程空出来再继续。等待期间：
//!
//! - 已有更早的 waiting → 本条 `skipped`（`skip_reason = thread_busy`）；
//! - 自动化被 pause / 删除 → `skipped`（`skip_reason = user`）；
//! - 超过 [`roostbot_store::WAIT_CAP`] → `skipped`（`thread_busy`）。
//!
//! ## 熔断
//!
//! 执行失败（起回合失败、模型不可用…）记到自动化的 `consecutive_failures`；
//! 达到该行的 `max_failures` 时由存储层在同一条 update 里停用并写
//! `disable_reason = 'max_failures'`。**成功**会清零计数。

use chrono::{DateTime, Utc};
use roostbot_core::{BotId, RunId, ThreadId, WorkspaceId};
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::{Thread, ThreadMetadata, ThreadOrigin, Workspace};
use roostbot_store::{
    ABANDONED_AFTER, Automation, AutomationStoreError, ExecutionStatus, ExecutionTrigger,
    ThreadStrategy, TriggerType, WAIT_CAP, local_date,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;

/// 价格监控运行时已接上：行情评估在 [`crate::price_monitor::tick`]，
/// 手动触发与行情命中都走 [`execute_fire`] 起回合。响应里透给调用方。
pub const PRICE_MONITOR_READY: bool = true;

/// 一次 `automation_fire` 的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireOutcome {
    /// 回合已接受并投递到线程。
    Fired { run_id: RunId, thread_id: ThreadId },
    /// 目标线程忙，执行记录已进 `waiting`；worker 需要重排下一次轮询。
    Waiting {
        execution_id: Uuid,
        thread_id: ThreadId,
    },
    /// 起回合失败；`disabled` = 这次失败触发了熔断。
    Failed { disabled: bool },
    /// 未执行（停用、等待超时、被更早的 waiting 挤掉、调度触发却没有执行记录…）。
    Skipped,
    /// 自动化在排队期间被删除。
    Missing,
}

/// 起回合失败：保留"是不是线程忙"这个信息，执行器据此决定回 waiting 还是失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutorError {
    pub message: String,
    /// 线程在准入窗口里被别的回合抢走（409），应回到 waiting 而不是记失败。
    pub turn_in_progress: bool,
}

impl ExecutorError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            turn_in_progress: false,
        }
    }
}

impl From<crate::error::ApiError> for ExecutorError {
    fn from(err: crate::error::ApiError) -> Self {
        // 只有"线程被另一个回合占住"该回到 waiting；模型不可改等 409 是失败。
        let turn_in_progress =
            err.detail_json().get("code").and_then(Value::as_str) == Some("turn_in_progress");
        Self {
            message: err.to_string(),
            turn_in_progress,
        }
    }
}

/// 起回合的执行器。抽成 trait 是为了测试能注入失败，不需要真模型。
#[async_trait::async_trait]
pub trait AutomationExecutor: Send + Sync + std::fmt::Debug {
    /// 在 `thread_id` 上起回合；失败返回原因。
    async fn execute(
        &self,
        state: &AppState,
        automation: &Automation,
        thread_id: ThreadId,
    ) -> Result<RunId, ExecutorError>;
}

/// 默认执行器：把 `instruction` 发进解析出的线程。
#[derive(Debug, Default, Clone, Copy)]
pub struct ThreadTurnExecutor;

#[async_trait::async_trait]
impl AutomationExecutor for ThreadTurnExecutor {
    async fn execute(
        &self,
        state: &AppState,
        automation: &Automation,
        thread_id: ThreadId,
    ) -> Result<RunId, ExecutorError> {
        let started = crate::turn::start_turn_with_source(
            state,
            // 线程由 A 批的解析逻辑给出（new = 每条新线程 / continue = pin），
            // 构造器用 approval 批引入的 `StartTurn::user`（prompt 变成 Option）。
            {
                let mut start = crate::turn::StartTurn::user(
                    thread_id,
                    automation.user_id.clone(),
                    automation.instruction.clone(),
                );
                start.model.clone_from(&automation.llm_model);
                start
            },
            roostbot_telemetry::RunSource::Automation,
        )
        .await?;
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

/// 同 [`execute_fire`]，但执行器可注入（测试用假执行器制造连续失败 / 记录线程）。
pub async fn execute_fire_with(
    executor: &dyn AutomationExecutor,
    state: &AppState,
    automation_id: Uuid,
    execution_id: Option<Uuid>,
    manual: bool,
) -> Result<FireOutcome, String> {
    let store = state.stores.automations.clone();
    let Some(mut automation) = store
        .get(automation_id)
        .await
        .map_err(|err| err.to_string())?
    else {
        return Ok(FireOutcome::Missing);
    };
    // 调度器与手动触发一定带执行记录。价格命中按设计以 `None` 调用：补一条
    // scheduled 记录再起回合，这样成功 / 失败 / 等待都有行可结算。去重仍在
    // `metadata.price_monitor`，不读这行。其它触发类型没有记录就不能凭空起回合。
    let execution_id = match execution_id {
        Some(id) => id,
        None if automation.trigger_type == TriggerType::Price => {
            match store
                .open_execution(automation_id, ExecutionTrigger::Scheduled, Utc::now())
                .await
            {
                Ok(execution) => execution.id,
                Err(AutomationStoreError::NotFound(_)) => return Ok(FireOutcome::Missing),
                Err(err) => return Err(err.to_string()),
            }
        }
        None => return Ok(FireOutcome::Skipped),
    };
    let Some(execution) = store
        .get_execution(automation_id, execution_id)
        .await
        .map_err(|err| err.to_string())?
    else {
        return Ok(FireOutcome::Missing);
    };
    if execution.status.is_terminal() {
        return Ok(FireOutcome::Skipped);
    }

    let now = Utc::now();

    // ─── 已在 waiting：检查更早的 waiting / 截止时间 / 线程是否空出来 ──
    if execution.status == ExecutionStatus::Waiting {
        if store
            .has_earlier_waiting_execution(automation_id, execution_id)
            .await
            .map_err(|err| err.to_string())?
        {
            store
                .settle_skipped(automation_id, execution_id, "thread_busy", now)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(FireOutcome::Skipped);
        }
        let deadline = parse_time(&execution.created_at).map(|created| created + WAIT_CAP);
        if deadline.is_some_and(|deadline| now >= deadline) {
            store
                .settle_skipped(automation_id, execution_id, "thread_busy", now)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(FireOutcome::Skipped);
        }
        if !automation.enabled && !manual {
            store
                .settle_skipped(automation_id, execution_id, "user", now)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(FireOutcome::Skipped);
        }
        if let Some(thread_id) = execution.conversation_thread_id
            && thread_busy(state, ThreadId::from_uuid(thread_id)).await?
        {
            store
                .touch_execution(execution_id, now)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(FireOutcome::Waiting {
                execution_id,
                thread_id: ThreadId::from_uuid(thread_id),
            });
        }
        // 线程已空：继续走下面的解析与起回合；`mark_running` 的 CAS 保证只有一个
        // 轮询真正起回合。
    } else if !automation.enabled && !manual {
        // 定时触发在排队期间被暂停 / 熔断：执行记录标 skipped，不启动回合。
        store
            .settle_skipped(automation_id, execution_id, "user", now)
            .await
            .map_err(|err| err.to_string())?;
        return Ok(FireOutcome::Skipped);
    }

    // ─── 解析工作区 + 目标线程 ────────────────────────────────────
    let Some(workspace) = resolve_workspace(state, &automation).await? else {
        store
            .settle_skipped(automation_id, execution_id, "workspace_missing", now)
            .await
            .map_err(|err| err.to_string())?;
        return Ok(FireOutcome::Skipped);
    };
    let pinned = usable_pinned_thread(state, &automation, &workspace).await?;
    let (thread_id, created) = match pinned {
        Some(thread_id) => (thread_id, false),
        None => (
            create_automation_thread(state, &automation, &workspace).await?,
            true,
        ),
    };

    // 线程忙：不是失败，进 waiting 排队。只有"已存在"的线程会忙；新建的一定空闲。
    if !created && thread_busy(state, thread_id).await? {
        if store
            .has_earlier_waiting_execution(automation_id, execution_id)
            .await
            .map_err(|err| err.to_string())?
        {
            store
                .settle_skipped(automation_id, execution_id, "thread_busy", now)
                .await
                .map_err(|err| err.to_string())?;
            return Ok(FireOutcome::Skipped);
        }
        if !store
            .mark_waiting(automation_id, execution_id, thread_id.as_uuid(), now)
            .await
            .map_err(|err| err.to_string())?
        {
            return Ok(FireOutcome::Skipped);
        }
        tracing::info!(%automation_id, %thread_id, "自动化等待线程空闲");
        return Ok(FireOutcome::Waiting {
            execution_id,
            thread_id,
        });
    }

    // 状态 CAS：pending/waiting → running。重复 job 只有一个能起回合。
    if !store
        .mark_running(automation_id, execution_id, thread_id.as_uuid(), now)
        .await
        .map_err(|err| err.to_string())?
    {
        return Ok(FireOutcome::Skipped);
    }

    match executor.execute(state, &automation, thread_id).await {
        Ok(run_id) => {
            store
                .record_success(
                    automation_id,
                    execution_id,
                    run_id.as_uuid(),
                    thread_id.as_uuid(),
                    thread_delivery_result(thread_id, &automation),
                    now,
                )
                .await
                .map_err(|err| err.to_string())?;
            tracing::info!(%automation_id, %run_id, %thread_id, "自动化已触发回合");
            Ok(FireOutcome::Fired { run_id, thread_id })
        }
        Err(error) => {
            if error.turn_in_progress {
                // 空闲检查与准入之间的竞态：另一个回合抢走了线程。回到 waiting，
                // 下轮 job 继续等，不记失败。
                store
                    .mark_waiting(automation_id, execution_id, thread_id.as_uuid(), now)
                    .await
                    .map_err(|err| err.to_string())?;
                return Ok(FireOutcome::Waiting {
                    execution_id,
                    thread_id,
                });
            }
            tracing::warn!(%automation_id, %error.message, "自动化触发失败");
            let updated = store
                .record_failure(
                    automation_id,
                    execution_id,
                    &error.message,
                    "server_error",
                    now,
                )
                .await
                .map_err(|err| err.to_string())?;
            // 刷新本地副本仅为可读性；存储层已经在同一条 update 里停用。
            if let Some(updated) = updated {
                automation = updated;
            }
            Ok(FireOutcome::Failed {
                disabled: !automation.enabled,
            })
        }
    }
}

/// 工作区：payload 里没有时落到用户的 Home（与起回合的落点一致）。
async fn resolve_workspace(
    state: &AppState,
    automation: &Automation,
) -> Result<Option<Workspace>, String> {
    if let Some(id) = automation.workspace_id {
        let workspace = state
            .stores
            .workspace
            .get(WorkspaceId::from_uuid(id))
            .await
            .map_err(|err| err.to_string())?;
        Ok(workspace.filter(|workspace| workspace.owner_id == automation.user_id))
    } else {
        let home = crate::conversation::home_workspace(state, &automation.user_id);
        state
            .stores
            .workspace
            .ensure_home(home)
            .await
            .map(Some)
            .map_err(|err| err.to_string())
    }
}

/// 可用的 pin：线程还在、属于该用户、且在同一工作区。任何一条不满足都当作
/// "没有 pin"（dsalpha `_turn_place` 的口径），由调用方重建并重新 pin。
async fn usable_pinned_thread(
    state: &AppState,
    automation: &Automation,
    workspace: &Workspace,
) -> Result<Option<ThreadId>, String> {
    if automation.thread_strategy != ThreadStrategy::Continue {
        return Ok(None);
    }
    let Some(pinned) = automation.conversation_thread_id else {
        return Ok(None);
    };
    let thread_id = ThreadId::from_uuid(pinned);
    let thread = state
        .stores
        .thread
        .load_thread(thread_id)
        .await
        .map_err(|err| err.to_string())?;
    let Some(thread) = thread else {
        tracing::info!(%thread_id, "自动化 pin 的线程不存在，重建");
        return Ok(None);
    };
    let owner = state
        .stores
        .thread
        .owner(thread_id)
        .await
        .map_err(|err| err.to_string())?;
    if owner.as_deref() != Some(automation.user_id.as_str())
        || thread.workspace_id.as_uuid() != workspace.id.as_uuid()
    {
        tracing::info!(
            %thread_id,
            "自动化 pin 的线程不在该用户的工作区，重建"
        );
        return Ok(None);
    }
    Ok(Some(thread_id))
}

/// 新建线程：标题 `名称 — 当地日期`，带上来源元数据与 bot 身份；
/// `continue` 策略同时把新线程 pin 回自动化。
async fn create_automation_thread(
    state: &AppState,
    automation: &Automation,
    workspace: &Workspace,
) -> Result<ThreadId, String> {
    let thread_id = ThreadId::now();
    let date = local_date(&automation.timezone, Utc::now());
    let title = truncate_chars(&format!("{} — {date}", automation.name), 255);
    let origin = ThreadOrigin {
        kind: "automation".to_owned(),
        id: automation.id.to_string(),
        name: automation.name.clone(),
    };
    let settings = ThreadSettings {
        metadata: Some(ThreadMetadata {
            origin: Some(origin.clone()),
            ..ThreadMetadata::default()
        }),
        ..ThreadSettings::default()
    };
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: workspace.id,
                title: Some(title),
                parent_thread_id: None,
                bot_id: automation.bot_id.map(BotId::from_uuid),
                settings: settings.clone(),
                updated_at: String::new(),
            },
            &automation.user_id,
        )
        .await
        .map_err(|err| err.to_string())?;
    // PG 的 `create` 不写 settings（只有内存实现会保留）：补一次，保证
    // `metadata.origin` 在真库也落盘。随后的 `start_turn` 写模型时会保留它
    // （它从读出的 settings 整对象改 model）。
    state
        .stores
        .thread
        .set_settings(thread_id, settings)
        .await
        .map_err(|err| err.to_string())?;
    // start_turn 只在线程**原本不存在**时写 `thread_created`；这里线程已经建好，
    // 所以由自动化补这一条变更流（带上 origin，前端可区分来源）。
    crate::conversation::record_thread_event(
        state.stores.user_center.as_ref(),
        &automation.user_id,
        thread_id,
        roostbot_store::ThreadEventKind::ThreadCreated,
        json!({
            "workspace_id": workspace.id.to_string(),
            "origin": {
                "type": origin.kind,
                "id": origin.id,
                "name": origin.name,
            },
        }),
    )
    .await;
    if automation.thread_strategy == ThreadStrategy::Continue {
        state
            .stores
            .automations
            .set_conversation_thread(automation.id, thread_id.as_uuid())
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(thread_id)
}

async fn thread_busy(state: &AppState, thread_id: ThreadId) -> Result<bool, String> {
    Ok(state
        .stores
        .thread
        .running_run(thread_id)
        .await
        .map_err(|err| err.to_string())?
        .is_some())
}

/// 线程内的投递结果。外部渠道（slack 等）在写入 API 就 501 拒绝，
/// 这里只记真实发生的"回合已写进目标线程"。
fn thread_delivery_result(thread_id: ThreadId, automation: &Automation) -> Value {
    let mut attempts = vec![json!({
        "method": "thread",
        "success": true,
        "address": thread_id.to_string(),
        "via": "agent",
        "error": null,
    })];
    if let Some(external) = external_delivery_methods(automation) {
        // 历史行（或绕过 API 的写入）里可能留着外部渠道：不假装发出去。
        for method in external {
            attempts.push(json!({
                "method": method,
                "success": false,
                "address": null,
                "via": null,
                "error": "delivery_unsupported",
            }));
        }
    }
    Value::Array(attempts)
}

/// `delivery_config.methods` 里非 thread 的渠道。
#[must_use]
pub fn external_delivery_methods(automation: &Automation) -> Option<Vec<String>> {
    let methods = automation
        .delivery_config
        .as_ref()
        .and_then(|config| config.get("methods"))
        .and_then(Value::as_array)?;
    let external: Vec<String> = methods
        .iter()
        .filter_map(Value::as_str)
        .filter(|method| !method.trim().is_empty() && *method != "thread")
        .map(ToOwned::to_owned)
        .collect();
    (!external.is_empty()).then_some(external)
}

fn parse_time(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn truncate_chars(raw: &str, max: usize) -> String {
    raw.chars().take(max).collect()
}

/// 校验价格触发配置（B 批的评估器只读这个结构，不在这里实现）。
///
/// 形状与 `apps/web/src/types/automation.ts` 的 `PriceTriggerConfig` 一致：
/// ```json
/// {
///   "symbol": "AAPL",
///   "market": "stock",
///   "conditions": [{"type": "price_above", "value": 200}],
///   "retrigger": {"mode": "one_shot"}
/// }
/// ```
pub fn validate_price_trigger_config(config: &Value) -> Result<(), String> {
    let Some(object) = config.as_object() else {
        return Err("trigger_config 必须是对象".to_owned());
    };
    let symbol = object
        .get("symbol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty() && symbol.chars().count() <= 10);
    if symbol.is_none() {
        return Err("trigger_config.symbol 必须是 1–10 个字符的代码".to_owned());
    }
    if let Some(market) = object.get("market") {
        match market.as_str() {
            Some("stock" | "index") => {}
            _ => return Err("trigger_config.market 只能是 stock 或 index".to_owned()),
        }
    }
    let Some(conditions) = object.get("conditions").and_then(Value::as_array) else {
        return Err("trigger_config.conditions 必须是非空数组".to_owned());
    };
    if conditions.is_empty() {
        return Err("trigger_config.conditions 必须是非空数组".to_owned());
    }
    for condition in conditions {
        let Some(condition) = condition.as_object() else {
            return Err("trigger_config.conditions 的每一项必须是对象".to_owned());
        };
        match condition.get("type").and_then(Value::as_str) {
            Some("price_above" | "price_below" | "pct_change_above" | "pct_change_below") => {}
            _ => {
                return Err(
                    "trigger_config.conditions[].type 非法（price_above / price_below / \
                     pct_change_above / pct_change_below）"
                        .to_owned(),
                );
            }
        }
        if !condition
            .get("value")
            .and_then(Value::as_f64)
            .is_some_and(|value| value > 0.0)
        {
            return Err("trigger_config.conditions[].value 必须是正数".to_owned());
        }
        if let Some(reference) = condition.get("reference") {
            match reference.as_str() {
                Some("previous_close" | "day_open") => {}
                _ => {
                    return Err(
                        "trigger_config.conditions[].reference 只能是 previous_close 或 day_open"
                            .to_owned(),
                    );
                }
            }
        }
    }
    if let Some(retrigger) = object.get("retrigger") {
        let Some(retrigger) = retrigger.as_object() else {
            return Err("trigger_config.retrigger 必须是对象".to_owned());
        };
        match retrigger.get("mode").and_then(Value::as_str) {
            Some("one_shot") => {}
            Some("recurring") => {
                if let Some(cooldown) = retrigger.get("cooldown_seconds") {
                    let Some(cooldown) = cooldown.as_i64() else {
                        return Err(
                            "trigger_config.retrigger.cooldown_seconds 必须是整数".to_owned()
                        );
                    };
                    if cooldown < 14_400 {
                        return Err(
                            "trigger_config.retrigger.cooldown_seconds 至少 14400 秒（4 小时）"
                                .to_owned(),
                        );
                    }
                }
            }
            _ => {
                return Err("trigger_config.retrigger.mode 只能是 one_shot 或 recurring".to_owned());
            }
        }
    }
    Ok(())
}

/// 一次执行是否算 abandoned（worker 启动清扫用常量，测试可直接引用）。
#[must_use]
pub fn abandoned_after() -> chrono::TimeDelta {
    ABANDONED_AFTER
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use roostbot_core::{Env, RunId, Settings, WorkspaceId};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::workspace::{WorkspaceAccess, WorkspaceStatus};
    use roostbot_protocol::{Thread, Workspace};
    use roostbot_store::{ExecutionStatus, NewAutomation, ThreadStrategy, TriggerType};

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
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    #[derive(Debug, Clone)]
    struct FakeExecutor {
        ok: bool,
        threads: Arc<Mutex<Vec<ThreadId>>>,
    }

    impl FakeExecutor {
        fn ok() -> Self {
            Self {
                ok: true,
                threads: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn failing() -> Self {
            Self {
                ok: false,
                threads: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn seen(&self) -> Vec<ThreadId> {
            self.threads.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AutomationExecutor for FakeExecutor {
        async fn execute(
            &self,
            _state: &AppState,
            _automation: &Automation,
            thread_id: ThreadId,
        ) -> Result<RunId, ExecutorError> {
            self.threads.lock().unwrap().push(thread_id);
            if self.ok {
                Ok(RunId::now())
            } else {
                Err(ExecutorError::new("假执行器：模型不可用"))
            }
        }
    }

    struct Harness {
        state: AppState,
        workspace: Workspace,
    }

    impl Harness {
        async fn new() -> Self {
            let state = AppState::new(test_settings(), None);
            let workspace = state
                .stores
                .workspace
                .create(Workspace {
                    id: WorkspaceId::now(),
                    owner_id: "user-a".to_owned(),
                    name: "lab".to_owned(),
                    description: None,
                    access: WorkspaceAccess::WorkspaceWrite,
                    status: WorkspaceStatus::Ready,
                    computer_id: None,
                    dir_name: "lab".to_owned(),
                    root_path: "/tmp/lab".to_owned(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .expect("建工作区");
            Self { state, workspace }
        }

        async fn create_automation(
            &self,
            strategy: ThreadStrategy,
            trigger: TriggerType,
            max_failures: u32,
        ) -> Uuid {
            let id = Uuid::now_v7();
            self.state
                .stores
                .automations
                .create(NewAutomation {
                    id,
                    user_id: "user-a".to_owned(),
                    name: "复盘".to_owned(),
                    description: None,
                    trigger_type: trigger,
                    cron_expression: Some("0 9 * * *".to_owned()),
                    timezone: "America/New_York".to_owned(),
                    trigger_config: None,
                    next_run_at: Some(Utc::now() + chrono::TimeDelta::hours(1)),
                    instruction: "总结一下".to_owned(),
                    workspace_id: Some(self.workspace.id.as_uuid()),
                    llm_model: None,
                    bot_id: None,
                    thread_strategy: strategy,
                    conversation_thread_id: None,
                    enabled: true,
                    max_failures,
                    delivery_config: None,
                    metadata: None,
                })
                .await
                .expect("建自动化");
            id
        }

        async fn trigger(&self, automation_id: Uuid) -> Uuid {
            self.state
                .stores
                .automations
                .trigger(automation_id, Utc::now())
                .await
                .expect("手动触发")
                .id
        }

        async fn thread(&self, id: ThreadId) -> Option<roostbot_protocol::Thread> {
            self.state
                .stores
                .thread
                .load_thread(id)
                .await
                .expect("读线程")
        }

        async fn seed_thread(&self, workspace_id: WorkspaceId) -> ThreadId {
            let thread_id = ThreadId::now();
            self.state
                .stores
                .thread
                .create(
                    Thread {
                        id: thread_id,
                        workspace_id,
                        title: Some("旧会话".to_owned()),
                        parent_thread_id: None,
                        bot_id: None,
                        settings: ThreadSettings::default(),
                        updated_at: String::new(),
                    },
                    "user-a",
                )
                .await
                .expect("建线程");
            thread_id
        }
    }

    #[tokio::test]
    async fn new_strategy_creates_a_thread_per_fire_with_origin_and_title() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Cron, 3)
            .await;
        let executor = FakeExecutor::ok();

        for _ in 0..2 {
            let execution = harness.trigger(id).await;
            let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), false)
                .await
                .expect("执行");
            assert!(matches!(outcome, FireOutcome::Fired { .. }), "{outcome:?}");
        }

        let seen = executor.seen();
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0], seen[1], "new 策略每次触发都必须是新线程");
        let thread = harness.thread(seen[0]).await.expect("线程存在");
        assert!(
            thread
                .title
                .as_deref()
                .unwrap_or_default()
                .starts_with("复盘 — "),
            "标题应是 名称 — 日期: {:?}",
            thread.title
        );
        let origin = thread
            .settings
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.origin.as_ref())
            .expect("线程带 origin");
        assert_eq!(origin.kind, "automation");
        assert_eq!(origin.id, id.to_string());
        assert_eq!(origin.name, "复盘");
        assert_eq!(
            thread.workspace_id.as_uuid(),
            harness.workspace.id.as_uuid()
        );
        // 成功后执行记录 completed，且投递结果写进线程地址。
        let execution = harness
            .state
            .stores
            .automations
            .list_executions(id, 10)
            .await
            .unwrap();
        assert_eq!(execution[0].status, ExecutionStatus::Completed);
        assert_eq!(
            execution[0].delivery_result.as_ref().unwrap()[0]["method"],
            "thread"
        );
    }

    #[tokio::test]
    async fn continue_reuses_the_pinned_thread() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        let executor = FakeExecutor::ok();

        let first = harness.trigger(id).await;
        execute_fire_with(&executor, &harness.state, id, Some(first), false)
            .await
            .expect("执行");
        let pinned = harness
            .state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .unwrap()
            .conversation_thread_id
            .expect("continue 应 pin 线程");

        let second = harness.trigger(id).await;
        execute_fire_with(&executor, &harness.state, id, Some(second), false)
            .await
            .expect("执行");
        let seen = executor.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], seen[1], "continue 必须复用同一条线程");
        assert_eq!(seen[0].as_uuid(), pinned);
    }

    #[tokio::test]
    async fn continue_repins_when_pinned_thread_is_in_another_workspace() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        // 同一用户、但另一个工作区的线程：pin 不可用，应重建并重新 pin。
        let other_workspace = WorkspaceId::now();
        let stale = harness.seed_thread(other_workspace).await;
        harness
            .state
            .stores
            .automations
            .set_conversation_thread(id, stale.as_uuid())
            .await
            .unwrap();

        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), false)
            .await
            .expect("执行");
        assert!(matches!(outcome, FireOutcome::Fired { .. }));
        let seen = executor.seen();
        assert_ne!(seen[0], stale, "pin 失效必须新建线程");
        let fresh_pin = harness
            .state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .unwrap()
            .conversation_thread_id
            .expect("重新 pin");
        assert_eq!(fresh_pin, seen[0].as_uuid());
        assert_eq!(
            harness
                .thread(seen[0])
                .await
                .unwrap()
                .workspace_id
                .as_uuid(),
            harness.workspace.id.as_uuid()
        );
    }

    #[tokio::test]
    async fn busy_pinned_thread_marks_the_execution_waiting() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        let pinned = harness.seed_thread(harness.workspace.id).await;
        harness
            .state
            .stores
            .automations
            .set_conversation_thread(id, pinned.as_uuid())
            .await
            .unwrap();
        harness
            .state
            .stores
            .thread
            .begin_run(pinned, RunId::now())
            .await
            .expect("占住线程");

        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), false)
            .await
            .expect("执行");
        assert!(
            matches!(outcome, FireOutcome::Waiting { .. }),
            "线程忙应 waiting 而不是失败: {outcome:?}"
        );
        assert!(executor.seen().is_empty(), "线程忙时不应起回合");
        let record = harness
            .state
            .stores
            .automations
            .get_execution(id, execution)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, ExecutionStatus::Waiting);
        assert_eq!(record.conversation_thread_id, Some(pinned.as_uuid()));
    }

    #[tokio::test]
    async fn waiting_resumes_when_the_thread_frees() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        let pinned = harness.seed_thread(harness.workspace.id).await;
        harness
            .state
            .stores
            .automations
            .set_conversation_thread(id, pinned.as_uuid())
            .await
            .unwrap();
        let run_id = RunId::now();
        harness
            .state
            .stores
            .thread
            .begin_run(pinned, run_id)
            .await
            .expect("占住线程");
        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        assert!(matches!(
            execute_fire_with(&executor, &harness.state, id, Some(execution), false)
                .await
                .unwrap(),
            FireOutcome::Waiting { .. }
        ));

        // 回合结束，线程空出来。
        let turn_id = roostbot_core::TurnId::now();
        harness
            .state
            .stores
            .thread
            .append(
                pinned,
                roostbot_store::ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status: roostbot_protocol::TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("结束回合");

        let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), false)
            .await
            .expect("执行");
        assert!(matches!(outcome, FireOutcome::Fired { .. }), "{outcome:?}");
        assert_eq!(executor.seen(), vec![pinned]);
    }

    #[tokio::test]
    async fn earlier_waiting_makes_the_later_execution_skip_thread_busy() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        let pinned = harness.seed_thread(harness.workspace.id).await;
        harness
            .state
            .stores
            .automations
            .set_conversation_thread(id, pinned.as_uuid())
            .await
            .unwrap();
        harness
            .state
            .stores
            .thread
            .begin_run(pinned, RunId::now())
            .await
            .expect("占住线程");
        let executor = FakeExecutor::ok();

        let earlier = harness.trigger(id).await;
        assert!(matches!(
            execute_fire_with(&executor, &harness.state, id, Some(earlier), false)
                .await
                .unwrap(),
            FireOutcome::Waiting { .. }
        ));
        let later = harness.trigger(id).await;
        assert_eq!(
            execute_fire_with(&executor, &harness.state, id, Some(later), false)
                .await
                .unwrap(),
            FireOutcome::Skipped
        );
        let record = harness
            .state
            .stores
            .automations
            .get_execution(id, later)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, ExecutionStatus::Skipped);
        assert_eq!(record.skip_reason.as_deref(), Some("thread_busy"));
    }

    #[tokio::test]
    async fn failures_disable_at_max_failures() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Cron, 2)
            .await;
        let executor = FakeExecutor::failing();
        for attempt in 1..=2 {
            let execution = harness.trigger(id).await;
            let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), false)
                .await
                .expect("执行");
            assert_eq!(
                outcome,
                FireOutcome::Failed {
                    disabled: attempt == 2
                }
            );
        }
        let automation = harness
            .state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .unwrap();
        assert!(!automation.enabled);
        assert_eq!(automation.disable_reason.as_deref(), Some("max_failures"));
        assert_eq!(automation.next_run_at, None);
    }

    #[tokio::test]
    async fn once_success_records_last_run() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Once, 3)
            .await;
        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        execute_fire_with(&executor, &harness.state, id, Some(execution), false)
            .await
            .expect("执行");
        let automation = harness
            .state
            .stores
            .automations
            .get(id)
            .await
            .unwrap()
            .unwrap();
        // trigger 是手动触发，不动 next_run_at；这里只验证 once 成功后会写 last_run_at。
        assert!(automation.last_run_at.is_some());
    }

    #[tokio::test]
    async fn abandoned_waiting_settles_interrupted() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::Continue, TriggerType::Cron, 3)
            .await;
        let pinned = harness.seed_thread(harness.workspace.id).await;
        harness
            .state
            .stores
            .automations
            .set_conversation_thread(id, pinned.as_uuid())
            .await
            .unwrap();
        harness
            .state
            .stores
            .thread
            .begin_run(pinned, RunId::now())
            .await
            .expect("占住线程");
        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        execute_fire_with(&executor, &harness.state, id, Some(execution), false)
            .await
            .unwrap();

        let settled = harness
            .state
            .stores
            .automations
            .settle_abandoned(Utc::now() + chrono::TimeDelta::minutes(10), ABANDONED_AFTER)
            .await
            .unwrap();
        assert_eq!(settled, vec![(id, execution)]);
        let record = harness
            .state
            .stores
            .automations
            .get_execution(id, execution)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, ExecutionStatus::Failed);
        assert_eq!(record.failure_reason.as_deref(), Some("interrupted"));
    }

    #[tokio::test]
    async fn price_manual_fire_starts_a_turn() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Price, 3)
            .await;
        let executor = FakeExecutor::ok();
        let execution = harness.trigger(id).await;
        // 手动触发的 job 带 manual=true：点「运行」就要起回合，不等行情条件。
        let outcome = execute_fire_with(&executor, &harness.state, id, Some(execution), true)
            .await
            .expect("执行");
        assert!(matches!(outcome, FireOutcome::Fired { .. }), "{outcome:?}");
        assert_eq!(executor.seen().len(), 1, "手动运行必须起一个回合");
        let record = harness
            .state
            .stores
            .automations
            .get_execution(id, execution)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, ExecutionStatus::Completed);
        assert!(record.skip_reason.is_none());
        assert!(record.run_id.is_some());
    }

    #[tokio::test]
    async fn price_hit_without_execution_opens_one_and_starts_a_turn() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Price, 3)
            .await;
        let executor = FakeExecutor::ok();
        // 行情命中按设计调用 execute_fire(id, None, false)。
        let outcome = execute_fire_with(&executor, &harness.state, id, None, false)
            .await
            .expect("执行");
        assert!(matches!(outcome, FireOutcome::Fired { .. }), "{outcome:?}");
        assert_eq!(executor.seen().len(), 1);
        let executions = harness
            .state
            .stores
            .automations
            .list_executions(id, 10)
            .await
            .unwrap();
        assert_eq!(executions.len(), 1, "命中必须补一条可结算的执行记录");
        assert_eq!(executions[0].status, ExecutionStatus::Completed);
        assert_eq!(executions[0].trigger_kind, ExecutionTrigger::Scheduled);
        assert!(executions[0].skip_reason.is_none());
    }

    #[tokio::test]
    async fn missing_execution_on_a_scheduled_automation_still_skips() {
        let harness = Harness::new().await;
        let id = harness
            .create_automation(ThreadStrategy::New, TriggerType::Cron, 3)
            .await;
        let executor = FakeExecutor::ok();
        let outcome = execute_fire_with(&executor, &harness.state, id, None, false)
            .await
            .expect("执行");
        assert_eq!(outcome, FireOutcome::Skipped);
        assert!(
            executor.seen().is_empty(),
            "cron / once 没有执行记录时不能凭空起回合"
        );
        let executions = harness
            .state
            .stores
            .automations
            .list_executions(id, 10)
            .await
            .unwrap();
        assert!(executions.is_empty());
    }

    #[test]
    fn price_trigger_config_validation_matches_the_frontend_type() {
        let good = json!({
            "symbol": "AAPL",
            "market": "stock",
            "conditions": [{"type": "price_above", "value": 200}],
            "retrigger": {"mode": "one_shot"}
        });
        assert!(validate_price_trigger_config(&good).is_ok());

        assert!(
            validate_price_trigger_config(&json!({"symbol": "AAPL"})).is_err(),
            "缺 conditions"
        );
        assert!(
            validate_price_trigger_config(&json!({
                "symbol": "AAPL",
                "conditions": [{"type": "nope", "value": 1}]
            }))
            .is_err()
        );
        assert!(
            validate_price_trigger_config(&json!({
                "symbol": "AAPL",
                "conditions": [{"type": "price_below", "value": -1}]
            }))
            .is_err()
        );
        assert!(
            validate_price_trigger_config(&json!({
                "symbol": "AAPL",
                "conditions": [{"type": "price_above", "value": 1}],
                "retrigger": {"mode": "recurring", "cooldown_seconds": 60}
            }))
            .is_err(),
            "recurring 的冷却至少 4 小时"
        );
    }
}

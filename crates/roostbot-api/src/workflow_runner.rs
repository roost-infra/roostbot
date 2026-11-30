//! `workflow_run` job 的执行器（issue #180）。
//!
//! 流程：claim run → 解析定义 → 原生 DAG 引擎 → 每个 agent 步骤走现有
//! `RealSubAgentSpawner`（即 subagent hub 的生产实现）→ 步骤/结果落盘 + 帧。
//!
//! **不新造 agent 循环**：子 agent 仍是普通 thread + turn，由既有引擎跑；
//! 这里只做编排、账本与进度。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::SubAgentSpawner;
use roostbot_agent::subagent::{ParentScope, SubAgentSpec, WaitOutcome};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::Notification;
use roostbot_store::{WorkflowRunStatus, WorkflowRunStep, WorkflowStore};
use roostbot_workflow::{
    AgentRequest, CancelToken, HostError, WorkflowDefinition, WorkflowError, WorkflowEvent,
    WorkflowHost, WorkflowObserver,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;
use crate::workflow_service::{parse_record_definition, resolve_definition, run_dir};

/// 取消轮询间隔。取消是协作式的：最多这个延迟后中断在等的子 agent。
const CANCEL_POLL: Duration = Duration::from_millis(500);

/// 执行一条 `workflow_run` job。
///
/// # Errors
/// 只有基础设施错误（读不到 run / 写终态失败）才返回 `Err` 让 job 退避；
/// 业务失败写在 run 行上并返回 `Ok`。
pub async fn run(state: &AppState, run_id: Uuid) -> Result<(), String> {
    let Some(run) = state
        .stores
        .workflow
        .get_run(run_id)
        .await
        .map_err(|err| format!("读 workflow run 失败: {err}"))?
    else {
        tracing::warn!(%run_id, "workflow run 不存在，跳过");
        return Ok(());
    };
    if run.status.is_terminal() {
        tracing::debug!(%run_id, status = run.status.as_str(), "workflow run 已终态");
        return Ok(());
    }
    if run.status == WorkflowRunStatus::Queued
        && !state
            .stores
            .workflow
            .claim_run(run_id)
            .await
            .map_err(|err| format!("claim workflow run 失败: {err}"))?
    {
        tracing::warn!(%run_id, "workflow run 已被其他 worker 认领");
        return Ok(());
    }

    let emit = |notification| {
        state.runs.emit_live(RunId::from_uuid(run_id), notification);
    };
    emit(Notification::WorkflowStarted {
        run_id,
        name: run.name.clone(),
    });

    let definition = match load_definition(state, &run.owner_id, &run.name, run.workflow_id).await {
        Ok(definition) => definition,
        Err(err) => return fail_run(state, run_id, err).await,
    };

    let cancel = CancelToken::new();
    let watcher = spawn_cancel_watcher(state, run_id, cancel.clone());

    let observer = RunObserver {
        state: state.clone(),
        run_id,
        started: Mutex::new(BTreeMap::new()),
    };
    let host = SubAgentHost {
        state: state.clone(),
        run_id,
        parent_thread: ThreadId::from_uuid(run.thread_id),
        parent_turn: TurnId::from_uuid(run_id),
        store: Arc::clone(&state.stores.workflow),
        cancel: cancel.clone(),
    };
    let outcome =
        roostbot_workflow::execute(&definition, &run.params, &host, &observer, &cancel).await;
    watcher.abort();

    match outcome {
        Ok(outcome) => {
            let result = json!({
                "run_id": run_id,
                "workflow": run.name,
                "status": "completed",
                "outputs": outcome.outputs,
            });
            let (result_ref, preview) = write_result(state, run_id, &result).await;
            state
                .stores
                .workflow
                .finish_run(
                    run_id,
                    WorkflowRunStatus::Completed,
                    result_ref.as_deref(),
                    None,
                    None,
                )
                .await
                .map_err(|err| format!("写 workflow run 终态失败: {err}"))?;
            state.runs.emit_live(
                RunId::from_uuid(run_id),
                Notification::WorkflowCompleted {
                    run_id,
                    result_preview: preview,
                    result_ref,
                },
            );
            tracing::info!(%run_id, "workflow run 完成");
            Ok(())
        }
        Err(WorkflowError::Cancelled) => {
            // 取消可能已由 API 写成终态；CAS 幂等。
            let _ = state
                .stores
                .workflow
                .finish_run(run_id, WorkflowRunStatus::Cancelled, None, None, None)
                .await;
            state.runs.emit_live(
                RunId::from_uuid(run_id),
                Notification::WorkflowCancelled { run_id },
            );
            tracing::info!(%run_id, "workflow run 已取消");
            Ok(())
        }
        Err(err) => fail_run(state, run_id, err).await,
    }
}

async fn fail_run(state: &AppState, run_id: Uuid, err: WorkflowError) -> Result<(), String> {
    let code = err.code().to_owned();
    let message = err.to_string();
    state
        .stores
        .workflow
        .finish_run(
            run_id,
            WorkflowRunStatus::Failed,
            None,
            Some(&message),
            None,
        )
        .await
        .map_err(|store_err| format!("写 workflow run 失败终态失败: {store_err}"))?;
    state.runs.emit_live(
        RunId::from_uuid(run_id),
        Notification::WorkflowFailed {
            run_id,
            code,
            message: message.chars().take(500).collect(),
        },
    );
    tracing::warn!(%run_id, error = %message, "workflow run 失败");
    Ok(())
}

async fn load_definition(
    state: &AppState,
    owner_id: &str,
    name: &str,
    workflow_id: Option<Uuid>,
) -> Result<WorkflowDefinition, WorkflowError> {
    if let Some(workflow_id) = workflow_id
        && let Some(record) = state
            .stores
            .workflow
            .get_by_id(workflow_id)
            .await
            .map_err(|err| WorkflowError::Store(err.to_string()))?
    {
        return parse_record_definition(&record);
    }
    let (definition, _) = resolve_definition(state, owner_id, name).await?;
    Ok(definition)
}

fn spawn_cancel_watcher(
    state: &AppState,
    run_id: Uuid,
    cancel: CancelToken,
) -> tokio::task::JoinHandle<()> {
    let store = Arc::clone(&state.stores.workflow);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(CANCEL_POLL).await;
            if cancel.is_cancelled() {
                return;
            }
            match store.is_cancelled(run_id).await {
                Ok(true) => cancel.cancel(),
                Ok(false) => {}
                Err(err) => tracing::warn!(%run_id, error = %err, "轮询 workflow run 取消状态失败"),
            }
        }
    })
}

async fn write_result(state: &AppState, run_id: Uuid, result: &Value) -> (Option<String>, String) {
    let preview: String = result.to_string().chars().take(500).collect();
    let dir = run_dir(state, run_id);
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(%run_id, error = %err, "建 workflow 结果目录失败");
        return (None, preview);
    }
    let path = dir.join("result.json");
    match tokio::fs::write(&path, result.to_string()).await {
        Ok(()) => (Some(path.to_string_lossy().into_owned()), preview),
        Err(err) => {
            tracing::warn!(%run_id, error = %err, "写 workflow 结果失败");
            (None, preview)
        }
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 把引擎事件写成 step 账本 / 磁盘输出 / SSE 帧。
struct RunObserver {
    state: AppState,
    run_id: Uuid,
    started: Mutex<BTreeMap<String, String>>,
}

#[async_trait]
impl WorkflowObserver for RunObserver {
    async fn event(&self, event: WorkflowEvent) {
        match event {
            WorkflowEvent::StepStarted {
                step_id,
                kind,
                label,
            } => {
                self.started
                    .lock()
                    .expect("步骤时刻表锁未被毒化")
                    .insert(step_id.clone(), now());
                if let Err(err) = self
                    .state
                    .stores
                    .workflow
                    .set_current_step(self.run_id, Some(&step_id))
                    .await
                {
                    tracing::warn!(%self.run_id, error = %err, "写 current_step 失败");
                }
                self.state.runs.emit_live(
                    RunId::from_uuid(self.run_id),
                    Notification::WorkflowStepStarted {
                        run_id: self.run_id,
                        step_id,
                        kind,
                        label,
                    },
                );
            }
            WorkflowEvent::StepDone {
                step_id,
                status,
                duration_ms,
                output,
                error,
            } => {
                let started_at = self
                    .started
                    .lock()
                    .expect("步骤时刻表锁未被毒化")
                    .remove(&step_id);
                let output_ref =
                    write_step_output(&self.state, self.run_id, &step_id, &output).await;
                let step = WorkflowRunStep {
                    run_id: self.run_id,
                    step_id: step_id.clone(),
                    attempt: 1,
                    status: status.to_owned(),
                    output_ref,
                    error: error.clone(),
                    started_at,
                    ended_at: Some(now()),
                };
                if let Err(err) = self.state.stores.workflow.upsert_step(step).await {
                    tracing::warn!(%self.run_id, error = %err, "写 workflow step 失败");
                }
                self.state.runs.emit_live(
                    RunId::from_uuid(self.run_id),
                    Notification::WorkflowStepDone {
                        run_id: self.run_id,
                        step_id,
                        status: status.to_owned(),
                        duration_ms,
                        error,
                    },
                );
            }
            WorkflowEvent::Log { message } => {
                self.state.runs.emit_live(
                    RunId::from_uuid(self.run_id),
                    Notification::WorkflowLog {
                        run_id: self.run_id,
                        message,
                    },
                );
            }
        }
    }
}

async fn write_step_output(
    state: &AppState,
    run_id: Uuid,
    step_id: &str,
    output: &Value,
) -> Option<String> {
    if output.is_null() {
        return None;
    }
    let safe_id = step_id.replace('/', "_");
    let dir = run_dir(state, run_id).join("steps").join(safe_id).join("1");
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        tracing::warn!(%run_id, step_id, error = %err, "建 workflow step 目录失败");
        return None;
    }
    let path = dir.join("output.json");
    match tokio::fs::write(&path, output.to_string()).await {
        Ok(()) => Some(path.to_string_lossy().into_owned()),
        Err(err) => {
            tracing::warn!(%run_id, step_id, error = %err, "写 workflow step 输出失败");
            None
        }
    }
}

/// `agent` 步骤的生产宿主：复用 `RealSubAgentSpawner`。
struct SubAgentHost {
    state: AppState,
    run_id: Uuid,
    parent_thread: ThreadId,
    parent_turn: TurnId,
    store: Arc<dyn WorkflowStore>,
    cancel: CancelToken,
}

#[async_trait]
impl WorkflowHost for SubAgentHost {
    async fn run_agent(&self, request: AgentRequest) -> Result<Value, HostError> {
        if request.cancel.is_cancelled() || self.cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let spawner = crate::subagent_spawner::RealSubAgentSpawner::from_state(self.state.clone());
        let role = request
            .subagent
            .clone()
            .unwrap_or_else(|| "general-purpose".to_owned());
        let spec = SubAgentSpec::new(request.prompt.clone()).with_role(role);
        let parent = ParentScope {
            thread_id: self.parent_thread,
            turn_id: self.parent_turn,
        };
        let handle = spawner
            .spawn(parent, spec)
            .await
            .map_err(|err| HostError::Failed(format!("spawn 子 agent 失败: {err}")))?;

        let wait = spawner.wait(&handle, Some(request.timeout));
        tokio::pin!(wait);
        let outcome: Result<WaitOutcome, roostbot_agent::subagent::SubAgentError> = loop {
            tokio::select! {
                result = &mut wait => break result,
                () = tokio::time::sleep(CANCEL_POLL) => {
                    if request.cancel.is_cancelled() || self.cancel.is_cancelled() {
                        let _ = spawner.close(&handle).await;
                        return Err(HostError::Cancelled);
                    }
                    match self.store.is_cancelled(self.run_id).await {
                        Ok(true) => {
                            let _ = spawner.close(&handle).await;
                            return Err(HostError::Cancelled);
                        }
                        Ok(false) => {}
                        Err(err) => tracing::warn!(run_id = %self.run_id, error = %err,
                            "轮询 workflow 取消状态失败"),
                    }
                }
            }
        };
        match outcome {
            Ok(WaitOutcome::Completed { summary }) => Ok(Value::String(summary)),
            Ok(WaitOutcome::Failed { error }) => Err(HostError::Failed(error)),
            Ok(WaitOutcome::TimedOut) => {
                let _ = spawner.close(&handle).await;
                Err(HostError::Timeout)
            }
            Err(err) => Err(HostError::Failed(err.to_string())),
        }
    }
}

/// `jobs.payload` 解出 run id。
///
/// # Errors
/// 载荷缺字段或不是 UUID。
pub fn run_id_from_payload(payload: &Value) -> Result<Uuid, String> {
    payload
        .get("workflow_run_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "workflow_run payload 缺 workflow_run_id".to_owned())?
        .parse()
        .map_err(|_| "workflow_run_id 不是合法 UUID".to_owned())
}

//! 父 run park 在子 run 终态（issue #81）。
//!
//! ## 问题
//!
//! `wait_agent` 的旧实现是在进程内 await `RunHub`：等待期间占着一个 tokio 任务、
//! 一个准入槽位、一条 SSE 通道，进程重启后"等待"直接消失。ADR 0016 决策 7 把
//! 可恢复性明确留给了这一批。
//!
//! ## 做法（详见 ADR 0022 与迁移 `0047_run_waits.sql`）
//!
//! ```text
//! before_tool(wait_agent)
//!   ├─ 子代理已终态 → Continue（工具自己立刻返回，不 park）
//!   └─ 仍在跑       → 落 run_waits 行 → Flow::Park
//!                        ↓
//!               父回合以 interrupted 收尾：释放准入槽 / 心跳 / 进程
//!                        ↓
//!   子 run 收口（watcher 正常结束 / run_reaper 清扫）
//!                        ↓
//!   run_waits.status = ready
//!                        ↓
//!   任意进程的 waker 条件 UPDATE 认领 → start_turn(StartTurn::resume)
//!   结果由 `ResumeCall::completed` 注入（不再执行 wait_agent）
//! ```
//!
//! **park 的决策放在 `before_tool`，而不是工具内部**：`ToolCallStarted` 在派发
//! 之后才发，所以在 `before_tool` 返回 `Flow::Park` 时历史里还没有这次调用。
//! 续跑回合物化 `tool_call + tool_result` 时因此不会重复（与审批续跑同形）。
//!
//! ## 超时
//!
//! `wait_agent.timeout_ms`（默认 120s）变成 `run_waits.deadline_at`：到点后
//! waker 也会唤醒父回合，结果按 `timed_out = true` 注入，与旧的阻塞语义一致。
//! 同进程的 park 会额外起一个定时器兜底；进程死了则由 worker 的 `run_waker`
//! job（以及重启时的启动唤醒）负责。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use roostbot_agent::engine::{CompletedCall, ResumeCall};
use roostbot_agent::message::ToolCall;
use roostbot_agent::middleware::{Flow, Middleware, TurnCtx};
use roostbot_agent::tool::ToolSurface;
use roostbot_core::RunId;
use roostbot_protocol::TurnStatus;
use roostbot_store::{NewRunWait, RunWait, StoreError, SubAgentStore, ThreadStore};
use roostbot_tools::subagent::{DEFAULT_WAIT_MS, WAIT_AGENT_TOOL, WaitAgentArgs};
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

/// 子 run 的终态（`run_waits.outcome`）。
pub const OUTCOME_COMPLETED: &str = "completed";
pub const OUTCOME_FAILED: &str = "failed";
pub const OUTCOME_CANCELLED: &str = "cancelled";
pub const OUTCOME_INTERRUPTED: &str = "interrupted";
/// 不是子 run 的终态，而是等待本身到点（工具结果的 `timed_out = true`）。
pub const OUTCOME_TIMED_OUT: &str = "timed_out";

/// 一次 wake 轮询最多唤醒多少行（防止积压把单个 job 卡太久）。
const MAX_WAKES_PER_TICK: usize = 8;
/// 起跑失败（线程忙 / 准入满）后的退避。
const WAKE_RETRY: TimeDelta = TimeDelta::seconds(5);
/// `wait_agent.timeout_ms` 的上限：再长也只是把父回合挂起更久。
/// 7 天与 `RunLease` 的上限一致，避免 `DateTime + TimeDelta` 在异常输入下溢出。
pub const MAX_WAIT_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

/// 把 `timeout_ms` 夹进安全区间并换算成 `TimeDelta`。
#[must_use]
pub fn wait_timeout(timeout_ms: Option<u64>) -> TimeDelta {
    let millis = timeout_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS);
    TimeDelta::try_milliseconds(i64::try_from(millis).unwrap_or(i64::MAX))
        .unwrap_or_else(|| TimeDelta::milliseconds(0))
}

/// turn 终态 → `run_waits.outcome`。
#[must_use]
pub const fn outcome_of_status(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => OUTCOME_TIMED_OUT,
        TurnStatus::Completed => OUTCOME_COMPLETED,
        TurnStatus::Failed => OUTCOME_FAILED,
        TurnStatus::Cancelled => OUTCOME_CANCELLED,
        TurnStatus::Interrupted => OUTCOME_INTERRUPTED,
    }
}

/// 终态没有摘要时的兜底文案（与 `RealSubAgentSpawner::result` 的措辞同源）。
#[must_use]
pub fn default_wait_message(outcome: &str) -> &'static str {
    match outcome {
        OUTCOME_COMPLETED => "（没有结论）",
        OUTCOME_CANCELLED => "子代理已取消",
        OUTCOME_INTERRUPTED => "子代理被中断",
        OUTCOME_FAILED => "子代理回合失败",
        _ => "子代理仍在运行",
    }
}

/// 中间件：`wait_agent` 在子代理仍在跑时 **park** 父回合。
///
/// 只有 `wait_agent` 一个工具会命中；其余调用一律 `Continue`。查不到子代理
/// （未知 target / 内存模式的占位 spawner）或存储不可用时同样 `Continue`：
/// 退化成旧的进程内等待，功能不丢。
#[derive(Debug)]
pub struct ParkGate {
    thread: Arc<dyn ThreadStore>,
    subagent: Arc<dyn SubAgentStore>,
}

impl ParkGate {
    #[must_use]
    pub fn new(thread: Arc<dyn ThreadStore>, subagent: Arc<dyn SubAgentStore>) -> Self {
        Self { thread, subagent }
    }
}

#[async_trait]
impl Middleware for ParkGate {
    fn name(&self) -> &'static str {
        "park_gate"
    }

    async fn before_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        _surface: &ToolSurface,
    ) -> Flow {
        if call.name != WAIT_AGENT_TOOL {
            return Flow::Continue;
        }
        let Ok(args) = serde_json::from_value::<WaitAgentArgs>(call.args.clone()) else {
            // 参数错让工具自己回 InvalidArgs，不要在这里吞掉。
            return Flow::Continue;
        };
        // 嵌套等待（子代理自己再调 wait_agent）暂不 park：子代理 run 的 watcher
        // 把 `interrupted` 当成子代理失败，不会追到 waker 起的续跑 run，于是
        // 祖父代理会提前收到"子代理被中断"。深度上限只有 2，退回旧的进程内
        // 阻塞等待是保守且正确的（代价见 ADR 0022）。
        match self.subagent.by_thread(ctx.scope.thread_id).await {
            Ok(Some(_)) => return Flow::Continue,
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    thread = %ctx.scope.thread_id,
                    error = %err,
                    "读当前线程的子代理登记失败，退回进程内等待"
                );
                return Flow::Continue;
            }
        }
        let record = match self.subagent.get(&args.target).await {
            Ok(Some(record)) => record,
            Ok(None) => return Flow::Continue,
            Err(err) => {
                tracing::warn!(name = %args.target, error = %err, "读子代理登记失败，退回进程内等待");
                return Flow::Continue;
            }
        };
        if record.status.is_terminal() {
            return Flow::Continue;
        }
        // watcher 可能还没把登记行写成终态：run 的终态更权威。
        match self
            .thread
            .run_for_turn(record.thread_id, record.turn_id)
            .await
        {
            Ok(Some(run)) if run.status != TurnStatus::Running => return Flow::Continue,
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(name = %args.target, error = %err, "读子代理回合失败，退回进程内等待");
                return Flow::Continue;
            }
        }
        let Some(parent_turn_id) = ctx.scope.turn_id else {
            // 没有 turn 上下文（直接驱动引擎的测试 / 工具直调）没有可续跑的历史。
            return Flow::Continue;
        };

        let now = Utc::now();
        let deadline_at = now + wait_timeout(args.timeout_ms);
        let wait = NewRunWait {
            parent_run_id: ctx.scope.run_id,
            parent_thread_id: ctx.scope.thread_id,
            parent_turn_id,
            child_run_id: record.run_id,
            child_thread_id: record.thread_id,
            agent_name: record.name.clone(),
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            tool_args: call.args.clone(),
            deadline_at,
        };
        let wait = match self.thread.record_run_wait(wait).await {
            Ok(wait) => wait,
            Err(err) => {
                // 存储写不进去 = 没有可恢复的等待。宁可退回进程内等待，
                // 也不要 park 一个没人会来唤醒的回合。
                tracing::warn!(name = %args.target, error = %err, "记录 run_wait 失败，退回进程内等待");
                return Flow::Continue;
            }
        };

        // 检查与落库之间的竞态：子 run 可能刚好结束，watcher 的 ready 更新
        // 早于这一行存在。再查一次，命中就立刻置 ready（waker 下一拍唤醒）。
        if let Ok(Some(run)) = self
            .thread
            .run_for_turn(record.thread_id, record.turn_id)
            .await
            && run.status != TurnStatus::Running
            && let Err(err) = self
                .thread
                .ready_run_wait(
                    record.run_id,
                    outcome_of_status(run.status),
                    None,
                    Utc::now(),
                )
                .await
        {
            tracing::warn!(name = %args.target, error = %err, "补写 run_wait ready 失败");
        }

        tracing::info!(
            parent_run = %ctx.scope.run_id,
            child_run = %record.run_id,
            agent = %record.name,
            deadline = %wait.deadline_at,
            "wait_agent：父回合 park，等待子代理终态"
        );
        Flow::Park {
            reason: format!("等待子代理 {} 结束", record.name),
            payload: json!({
                "wait_id": wait.id.to_string(),
                "agent": record.name,
                "child_run_id": record.run_id.to_string(),
                "deadline_ms": wait.deadline_at.timestamp_millis(),
            }),
        }
    }
}

/// 同进程的 park 定时器：到 deadline 主动唤醒一次（进程活着时不必等 worker）。
///
/// 只是**加速**：即使这个任务随进程消失，DB 里的 `deadline_at` 仍会被
/// worker 的 `run_waker` 认领。
pub fn spawn_timeout_wake(state: AppState, deadline_at: DateTime<Utc>) {
    tokio::spawn(async move {
        let now = Utc::now();
        if deadline_at > now {
            let delay = (deadline_at - now)
                .to_std()
                .unwrap_or_else(|_| Duration::from_secs(1));
            tokio::time::sleep(delay).await;
        }
        if let Err(err) = wake_ready_waits(&state, Utc::now(), "park-timeout").await {
            tracing::warn!(error = %err, "park 超时唤醒失败（worker 的 run_waker 会重试）");
        }
    });
}

/// 子 run 收口后调用：把等待置 ready 并**尽力**立刻唤醒。
///
/// 返回本次唤醒的父回合数。存储失败原样返回；唤醒失败只记日志——
/// worker 的 `run_waker` job 会在下一拍重试（`ready` 行还在）。
pub async fn child_finished(
    state: &AppState,
    child_run_id: RunId,
    outcome: &str,
    summary: Option<&str>,
) -> Result<usize, StoreError> {
    let ready = state
        .stores
        .thread
        .ready_run_wait(child_run_id, outcome, summary, Utc::now())
        .await?;
    if ready == 0 {
        return Ok(0);
    }
    match wake_ready_waits(state, Utc::now(), "subagent-finish").await {
        Ok(woken) => Ok(woken),
        Err(err) => {
            tracing::warn!(%child_run_id, error = %err, "唤醒等待中的父回合失败（worker 会重试）");
            Ok(0)
        }
    }
}

/// [`wake_ready_waits`] 的便捷形式：判定点取当前时刻（启动 / 定时任务用）。
pub async fn wake_ready_now(state: &AppState, worker: &str) -> Result<usize, StoreError> {
    wake_ready_waits(state, Utc::now(), worker).await
}

/// 认领并唤醒所有可唤醒的 `run_waits`（worker 的 `run_waker` job / 定时器 / watcher 共用）。
///
/// 每一行都以**子 run 的终态**为准重新解析结果（`run_status` + 登记行摘要），
/// 所以认领进程死在"认领之后、起跑之前"也不会丢结果：重新认领时再算一次。
pub async fn wake_ready_waits(
    state: &AppState,
    now: DateTime<Utc>,
    worker: &str,
) -> Result<usize, StoreError> {
    let stale_before = now - roostbot_db::CLAIM_STALE_AFTER;
    let mut woken = 0;
    for _ in 0..MAX_WAKES_PER_TICK {
        let Some(wait) = state
            .stores
            .thread
            .claim_run_wait(now, stale_before, worker)
            .await?
        else {
            break;
        };
        match wake_one(state, &wait).await {
            Ok(WakeOutcome::Started(run_id)) => {
                state
                    .stores
                    .thread
                    .finish_run_wait(wait.id, Some(run_id), Utc::now())
                    .await?;
                woken += 1;
            }
            Ok(WakeOutcome::AlreadyResumed) => {
                // 上一次认领已经起过续跑回合（历史里有这次调用的结果），只是
                // 没来得及写回：收口等待行，绝不再起第二个续跑回合。
                state
                    .stores
                    .thread
                    .finish_run_wait(wait.id, None, Utc::now())
                    .await?;
                woken += 1;
            }
            Ok(WakeOutcome::Busy) => {
                // 线程忙 / 准入满：放回去，下一拍再试（不阻塞本轮其它等待）。
                state
                    .stores
                    .thread
                    .release_run_wait(wait.id, Utc::now() + WAKE_RETRY, Utc::now())
                    .await?;
                break;
            }
            Err(err) => {
                tracing::warn!(
                    wait_id = %wait.id,
                    parent_thread = %wait.parent_thread_id,
                    error = %err,
                    "唤醒 run_wait 失败，退避后重试"
                );
                state
                    .stores
                    .thread
                    .release_run_wait(wait.id, Utc::now() + WAKE_RETRY, Utc::now())
                    .await?;
                break;
            }
        }
    }
    Ok(woken)
}

/// 唤醒一条等待的结果。
enum WakeOutcome {
    /// 续跑回合已起跑。
    Started(RunId),
    /// 历史里已经有这次工具调用的结果：上一次认领起过续跑，只是没写回。
    AlreadyResumed,
    /// 线程忙 / 准入满，可退避重试。
    Busy,
}

/// 唤醒一条等待：起一个续跑回合，把 wait 的结果注入历史。
///
/// 先查历史里的 `tool_result`：认领进程可能死在"起跑成功、写回 `done` 之前"，
/// 重新认领时不能再起第二个续跑回合（否则同一个 `call_id` 会在历史里出现两次）。
async fn wake_one(state: &AppState, wait: &RunWait) -> Result<WakeOutcome, ApiError> {
    if already_resumed(state, wait).await {
        return Ok(WakeOutcome::AlreadyResumed);
    }
    let owner = state
        .stores
        .thread
        .owner(wait.parent_thread_id)
        .await?
        .ok_or_else(|| ApiError::Internal(format!("run_wait {} 的父线程没有 owner", wait.id)))?;
    let completed = wait_result(state, wait).await;
    let call = ToolCall {
        id: wait.tool_call_id.clone(),
        name: wait.tool_name.clone(),
        args: wait.tool_args.clone(),
    };
    let started = start_turn(
        state,
        StartTurn::resume_with(
            wait.parent_thread_id,
            owner,
            vec![ResumeCall::completed(call, completed)],
        ),
    )
    .await;
    match started {
        Ok(started) => Ok(WakeOutcome::Started(started.run_id)),
        Err(ApiError::TurnInProgress { .. }) | Err(ApiError::TooManyRequests(_)) => {
            Ok(WakeOutcome::Busy)
        }
        Err(err) => Err(err),
    }
}

/// 历史里是否已经有这次 `wait_agent` 调用的结果（续跑幂等检查）。
async fn already_resumed(state: &AppState, wait: &RunWait) -> bool {
    const TAIL: usize = 500;
    match state
        .stores
        .thread
        .load_tail(wait.parent_thread_id, TAIL)
        .await
    {
        Ok(stored) => stored.items.iter().any(|item| {
            matches!(
                &item.kind,
                roostbot_protocol::item::ItemKind::ToolResult { call_id, .. }
                    if call_id == &wait.tool_call_id
            )
        }),
        Err(err) => {
            // 读不到历史不等于没续跑：按"还没有"处理，交给 start_turn 的
            // 线程级 CAS 兜底（真起过的话线程忙 → Busy）。
            tracing::warn!(wait_id = %wait.id, error = %err, "读父线程历史失败");
            false
        }
    }
}

/// 把一条等待解析成 `wait_agent` 的原始工具结果。
async fn wait_result(state: &AppState, wait: &RunWait) -> CompletedCall {
    let recorded = wait.outcome.as_deref();
    let run_status = state
        .stores
        .thread
        .run_status(wait.child_run_id)
        .await
        .ok()
        .flatten();
    // 优先级：watcher / 清扫写下的 outcome（最具体）→ 子 run 的实际状态 →
    // 等待超时。`running` 不能出现在 ready 行里，但 deadline 认领时它是常态。
    let outcome = recorded
        .map(ToOwned::to_owned)
        .or_else(|| {
            run_status
                .filter(|status| *status != TurnStatus::Running)
                .map(|status| outcome_of_status(status).to_owned())
        })
        .unwrap_or_else(|| OUTCOME_TIMED_OUT.to_owned());

    let summary = match wait.summary.clone().filter(|text| !text.is_empty()) {
        Some(summary) => Some(summary),
        None => state
            .stores
            .subagent
            .by_thread(wait.child_thread_id)
            .await
            .ok()
            .flatten()
            .and_then(|record| record.summary)
            .filter(|text| !text.is_empty()),
    };
    let message = summary.unwrap_or_else(|| default_wait_message(&outcome).to_owned());
    let timed_out = outcome == OUTCOME_TIMED_OUT;
    CompletedCall::ok(
        json!({ "message": message, "timed_out": timed_out }).to_string(),
        message,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use roostbot_agent::message::Role;
    use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
    use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::{ItemKind, ThreadSettings};
    use roostbot_protocol::{Thread, Turn};
    use roostbot_store::{
        NewSubAgent, RunWaitStatus, SubAgentStatus, SubAgentStore, ThreadEvent, ThreadStore,
    };
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::turn::StartTurn;

    const OWNER: &str = "user-park";

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn settings(tag: &str) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: std::env::temp_dir().join(format!("roostbot-park-{tag}-{}", Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state(tag: &str, model: Arc<dyn Model>) -> AppState {
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        AppState::builder(settings(tag), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build()
    }

    /// 父回合第一次调 `wait_agent`；看到任意 tool 结果后正常收尾。
    #[derive(Debug)]
    struct WaitingModel {
        target: std::sync::Mutex<String>,
        timeout_ms: u64,
        waited: AtomicUsize,
        finished: AtomicUsize,
    }

    impl WaitingModel {
        fn new(timeout_ms: u64) -> Self {
            Self {
                target: std::sync::Mutex::new(String::new()),
                timeout_ms,
                waited: AtomicUsize::new(0),
                finished: AtomicUsize::new(0),
            }
        }

        /// 子代理名字是 spawn/登记时才生成的，seed 之后补进模型。
        fn set_target(&self, target: &str) {
            *self.target.lock().expect("目标锁未被毒化") = target.to_owned();
        }
    }

    #[async_trait]
    impl Model for WaitingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            if request
                .messages
                .iter()
                .any(|message| message.role == Role::Tool)
            {
                self.finished.fetch_add(1, Ordering::SeqCst);
                return Ok(ModelResponse {
                    text: Some("父回合收到子代理结论".to_owned()),
                    ..ModelResponse::default()
                });
            }
            self.waited.fetch_add(1, Ordering::SeqCst);
            let target = self.target.lock().expect("目标锁未被毒化").clone();
            Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "wait-1".to_owned(),
                    name: WAIT_AGENT_TOOL.to_owned(),
                    args: serde_json::json!({
                        "target": target,
                        "timeout_ms": self.timeout_ms,
                    }),
                }],
                ..ModelResponse::default()
            })
        }
    }

    /// 永远直接回文本（另一个 worker 的模型）。
    #[derive(Debug)]
    struct FinalModel;

    #[async_trait]
    impl Model for FinalModel {
        async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            Ok(ModelResponse {
                text: Some("另一个 worker 续跑了父回合".to_owned()),
                ..ModelResponse::default()
            })
        }
    }

    struct Fixture {
        parent: ThreadId,
        child: ThreadId,
        name: String,
        child_run: RunId,
        child_turn: TurnId,
    }

    async fn seed_parent_child(state: &AppState) -> Fixture {
        let parent = ThreadId::now();
        let child = ThreadId::now();
        for (id, parent_of) in [(parent, None), (child, Some(parent))] {
            state
                .stores
                .thread
                .create(
                    Thread {
                        id,
                        workspace_id: WorkspaceId::default(),
                        title: Some("park".to_owned()),
                        parent_thread_id: parent_of,
                        bot_id: None,
                        settings: ThreadSettings::default(),
                        updated_at: String::new(),
                    },
                    OWNER,
                )
                .await
                .expect("建线程");
        }
        // 子 run 是真的在跑（有心跳），只是不在本测试进程里执行。
        let child_run = RunId::now();
        let child_turn = TurnId::now();
        state
            .stores
            .thread
            .begin_run(child, child_run)
            .await
            .expect("占住子线程");
        state
            .stores
            .thread
            .append(
                child,
                ThreadEvent::TurnStarted(Turn {
                    id: child_turn,
                    thread_id: child,
                    run_id: child_run,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写子回合");
        let name = roostbot_agent::SubAgentHub::next_id();
        state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name: name.as_str(),
                    thread_id: child,
                    parent_thread_id: parent,
                    user_id: OWNER,
                    parent_turn_id: TurnId::now(),
                    depth: 1,
                    role: Some("research"),
                    run_id: child_run,
                    turn_id: child_turn,
                },
                3,
            )
            .await
            .expect("登记子代理");
        Fixture {
            parent,
            child,
            name,
            child_run,
            child_turn,
        }
    }

    async fn start_parent(state: &AppState, fixture: &Fixture) -> crate::turn::StartedTurn {
        crate::turn::start_turn(
            state,
            StartTurn::user(fixture.parent, OWNER, "等子代理结束"),
        )
        .await
        .expect("起父回合")
    }

    async fn poll_until<T, F, Fut>(mut probe: F) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            assert!(tokio::time::Instant::now() < deadline, "等条件成立超时");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 等待父回合 park 完成（run 终态 + 准入槽归还）。
    async fn await_park(state: &AppState, started: crate::turn::StartedTurn) -> RunWait {
        poll_until(|| async {
            let parked = matches!(
                state.stores.thread.run_status(started.run_id).await,
                Ok(Some(TurnStatus::Interrupted))
            );
            // 终态落库之后还有取消登记 / 准入槽 / 心跳的收尾，一并等到。
            (parked && state.admission.in_flight_turns() == 0).then_some(())
        })
        .await;
        state
            .stores
            .thread
            .run_wait_for_parent_run(started.run_id)
            .await
            .expect("读等待行")
            .expect("park 必须落 run_waits 行")
    }

    /// 续跑回合的最终助手消息。
    async fn final_answer(state: &AppState, thread: ThreadId) -> Option<String> {
        let stored = state.stores.thread.load_tail(thread, 200).await.ok()?;
        stored.items.iter().rev().find_map(|item| match &item.kind {
            ItemKind::AgentMessage { text }
                if item.status == roostbot_protocol::item::ItemStatus::Completed =>
            {
                Some(text.clone())
            }
            _ => None,
        })
    }

    #[test]
    fn wait_timeout_defaults_and_clamps() {
        assert_eq!(wait_timeout(None), TimeDelta::milliseconds(120_000));
        assert_eq!(wait_timeout(Some(0)), TimeDelta::zero());
        assert_eq!(wait_timeout(Some(1_000)), TimeDelta::seconds(1));
        assert_eq!(
            wait_timeout(Some(u64::MAX)),
            TimeDelta::try_milliseconds(i64::try_from(MAX_WAIT_MS).unwrap()).unwrap(),
            "异常大的 timeout_ms 必须夹住，不能把 deadline 算溢出"
        );
    }

    #[test]
    fn terminal_outcomes_map_to_default_messages() {
        assert_eq!(outcome_of_status(TurnStatus::Completed), OUTCOME_COMPLETED);
        assert_eq!(outcome_of_status(TurnStatus::Running), OUTCOME_TIMED_OUT);
        assert_eq!(default_wait_message(OUTCOME_COMPLETED), "（没有结论）");
        assert_eq!(default_wait_message(OUTCOME_CANCELLED), "子代理已取消");
    }

    /// 核心验收：`wait_agent` 不占进程——父回合 park、准入槽归还、历史里没有
    /// 悬挂的工具调用；子代理收口后同一个进程把父回合续跑完。
    #[tokio::test]
    async fn wait_agent_parks_and_resumes_after_the_child_finishes() {
        let model = Arc::new(WaitingModel::new(60_000));
        let state = state("same-worker", model.clone());
        let fixture = seed_parent_child(&state).await;
        model.set_target(&fixture.name);

        let started = start_parent(&state, &fixture).await;
        let wait = await_park(&state, started).await;
        assert_eq!(wait.status, RunWaitStatus::Waiting);
        assert_eq!(wait.child_run_id, fixture.child_run);
        assert_eq!(wait.tool_call_id, "wait-1");
        assert_eq!(wait.tool_name, WAIT_AGENT_TOOL);
        // park 发生在派发之前：历史里不能有 tool_call（否则下一回合投影悬挂）。
        let stored = state
            .stores
            .thread
            .load_tail(fixture.parent, 100)
            .await
            .expect("读父历史");
        assert!(
            !stored
                .items
                .iter()
                .any(|item| matches!(item.kind, ItemKind::ToolCall { .. })),
            "park 前不能落 tool_call item"
        );

        // 子 run 正常收口 → watcher 的收口路径（置 ready + 唤醒）。
        state
            .stores
            .thread
            .append(
                fixture.child,
                ThreadEvent::TurnFinished {
                    run_id: fixture.child_run,
                    turn_id: fixture.child_turn,
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("收口子回合");
        state
            .stores
            .subagent
            .finish(
                &fixture.name,
                SubAgentStatus::Completed,
                Some("子代理找到了 3 处调用点"),
            )
            .await
            .expect("写子代理终态");
        let woken = child_finished(
            &state,
            fixture.child_run,
            OUTCOME_COMPLETED,
            Some("子代理找到了 3 处调用点"),
        )
        .await
        .expect("唤醒父回合");
        assert_eq!(woken, 1);

        let answer = poll_until(|| async { final_answer(&state, fixture.parent).await }).await;
        assert_eq!(answer, "父回合收到子代理结论");
        let done = state
            .stores
            .thread
            .run_wait_for_parent_run(started.run_id)
            .await
            .expect("读等待")
            .expect("等待行还在");
        assert_eq!(done.status, RunWaitStatus::Done);
        let resumed_run = done.resumed_run_id.expect("续跑 run 要落库");
        assert_eq!(
            state.stores.thread.run_status(resumed_run).await.unwrap(),
            Some(TurnStatus::Completed)
        );

        // 历史：wait_agent 的调用与结果成对，结果来自**注入**而不是重跑。
        let items = state
            .stores
            .thread
            .load_tail(fixture.parent, 200)
            .await
            .expect("读历史")
            .items;
        assert!(
            items.iter().any(|item| matches!(
                &item.kind,
                ItemKind::ToolCall { call_id, name, .. }
                    if call_id == "wait-1" && name == WAIT_AGENT_TOOL
            )),
            "续跑必须物化原工具调用"
        );
        let preview = items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::ToolResult {
                    call_id, preview, ..
                } if call_id == "wait-1" => Some(preview.clone()),
                _ => None,
            })
            .expect("续跑必须落工具结果");
        assert!(
            preview.contains("3 处调用点"),
            "注入的应是子代理结论，实际: {preview}"
        );
        assert_eq!(
            model.waited.load(Ordering::SeqCst),
            1,
            "只调一次 wait_agent"
        );
        assert_eq!(model.finished.load(Ordering::SeqCst), 1, "续跑只跑一次");
    }

    /// 等待超时：子代理还在跑，waker 按 deadline 唤醒，结果 `timed_out = true`
    /// （与旧的阻塞 wait_agent 语义一致）。
    #[tokio::test]
    async fn wait_timeout_wakes_the_parent_with_timed_out_result() {
        let model = Arc::new(WaitingModel::new(60_000));
        let state = state("timeout", model.clone());
        let fixture = seed_parent_child(&state).await;
        model.set_target(&fixture.name);

        let started = start_parent(&state, &fixture).await;
        let wait = await_park(&state, started).await;
        assert_eq!(wait.outcome, None, "子代理未收口，等待行没有终态");

        // 用未来时间模拟 deadline 到期（不真的 sleep 60 秒）。
        let woken = wake_ready_waits(&state, Utc::now() + TimeDelta::minutes(5), "test-timeout")
            .await
            .expect("超时唤醒");
        assert_eq!(woken, 1);

        let answer = poll_until(|| async { final_answer(&state, fixture.parent).await }).await;
        assert_eq!(answer, "父回合收到子代理结论");
        let items = state
            .stores
            .thread
            .load_tail(fixture.parent, 200)
            .await
            .expect("读历史")
            .items;
        let preview = items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::ToolResult {
                    call_id, preview, ..
                } if call_id == "wait-1" => Some(preview.clone()),
                _ => None,
            })
            .expect("续跑必须落工具结果");
        assert_eq!(preview, "子代理仍在运行");
        // 子代理仍占着线程（本测试没有收口它）。
        assert_eq!(
            state
                .stores
                .thread
                .run_status(fixture.child_run)
                .await
                .unwrap(),
            Some(TurnStatus::Running)
        );
    }

    /// 崩溃恢复验收：父 run 在一个 worker（A）park 后 A 死亡；子 run 由另一个
    /// worker（B）清扫收口；B 从 `run_waits` 行唤醒父回合——父回合不依赖 A 存活。
    #[tokio::test]
    async fn crashed_parent_is_resumed_by_another_worker() {
        let thread_store: Arc<dyn ThreadStore> = Arc::new(roostbot_store::MemoryThreadStore::new());
        let subagent_store: Arc<dyn SubAgentStore> =
            Arc::new(roostbot_store::MemorySubAgentStore::new());
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));

        let model_a = Arc::new(WaitingModel::new(60_000));
        let state_a = AppState::builder(settings("crash-a"), None)
            .with_thread_store(thread_store.clone())
            .with_subagent_store(subagent_store.clone())
            .with_catalog(catalog.clone())
            .with_model_factory(Arc::new(FixedModelFactory::new(model_a.clone())))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build();
        let fixture = seed_parent_child(&state_a).await;
        model_a.set_target(&fixture.name);
        let started = start_parent(&state_a, &fixture).await;
        let wait = await_park(&state_a, started).await;
        assert_eq!(wait.status, RunWaitStatus::Waiting);

        // worker A 死了：park 之后没有任何任务持有父 run / 连接。丢弃句柄。
        drop(state_a);
        drop(model_a);

        let state_b = AppState::builder(settings("crash-b"), None)
            .with_thread_store(thread_store.clone())
            .with_subagent_store(subagent_store.clone())
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(FinalModel))))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build();

        // 子 run 的心跳过期，被 B 的清扫收口；同一事务把等待行置 ready。
        let crash_now = Utc::now() + TimeDelta::minutes(16);
        let reaped = thread_store
            .reap_stale_runs(crash_now, TimeDelta::minutes(15))
            .await
            .expect("清扫");
        assert!(
            reaped.iter().any(|run| run.run_id == fixture.child_run),
            "子 run 必须被清扫收口"
        );
        let ready = thread_store
            .run_wait_for_parent_run(started.run_id)
            .await
            .expect("读等待")
            .expect("等待行还在");
        assert_eq!(ready.status, RunWaitStatus::Ready);
        assert_eq!(ready.outcome.as_deref(), Some(OUTCOME_INTERRUPTED));

        // B 的 waker 续跑父回合。
        let woken = wake_ready_waits(&state_b, crash_now, "worker-b")
            .await
            .expect("worker B 唤醒");
        assert_eq!(woken, 1);
        let answer = poll_until(|| async { final_answer(&state_b, fixture.parent).await }).await;
        assert_eq!(answer, "另一个 worker 续跑了父回合");

        let done = thread_store
            .run_wait_for_parent_run(started.run_id)
            .await
            .expect("读等待")
            .expect("等待行还在");
        assert_eq!(done.status, RunWaitStatus::Done);
        assert_eq!(
            thread_store
                .run_status(done.resumed_run_id.expect("续跑 run"))
                .await
                .unwrap(),
            Some(TurnStatus::Completed)
        );
        let items = thread_store
            .load_tail(fixture.parent, 200)
            .await
            .expect("读历史")
            .items;
        let preview = items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::ToolResult {
                    call_id, preview, ..
                } if call_id == "wait-1" => Some(preview.clone()),
                _ => None,
            })
            .expect("续跑必须落工具结果");
        assert_eq!(preview, "子代理被中断");
    }
}

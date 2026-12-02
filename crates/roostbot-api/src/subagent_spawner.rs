//! 真正的子代理运行层（批次 6c）。
//!
//! 前面几批只有 [`roostbot_agent::SubAgentSpawner`] 协议与一个测试用 `FakeSpawner`：
//! `spawn_agent` / `send_message` / `wait_agent` / `close_agent` 四个工具调了没有执行者。
//! 批量 6c 把它接上——**子代理就是另一个 thread**（ADR 0006），所以这里没有
//! 新的执行引擎：
//!
//! ```text
//! spawn:
//!   1. 建子线程（parent_thread_id = 父线程，owner = 同一用户，bot 身份/工作区继承父线程）
//!   2. turn::start_turn(prompt) 起子回合 —— HTTP 与 worker 共用的唯一入口
//!   3. 登记短名字 + 并发槽位（子代理登记表，迁移 0026）
//!   4. 后台等终态 → 写父线程一条 `ItemKind::SubAgentResult`
//! ```
//!
//! `send` 只能在子代理**当前回合结束之后**追加：同一线程同时只允许一个 running
//! run 是存储级不变量（`runs_one_running_per_thread`），在跑时直接回
//! [`SubAgentError::Transport`] 让父代理先 `wait_agent`。
//!
//! ## 等终态用 RunHub，不轮询数据库
//!
//! [`wait`](RealSubAgentSpawner::wait) 先看存储（回合已经结束就直接答），
//! 否则 `RunHub::subscribe` 订阅子回合的帧，等 `turn_completed`；
//! hub 已经退役（回合结束超过保留期）时退化为短间隔读存储。两条路都受
//! `timeout` 约束，**绝不**把调用方挂住。
//!
//! ## 上限
//!
//! - 并发：每父线程 `ROOSTBOT_SUBAGENT_MAX_CONCURRENCY`（默认 3）个在跑的子代理。
//!   硬约束在数据库（部分唯一索引 `subagents_running_slot`），不是进程内计数器；
//! - 深度：`ROOSTBOT_SUBAGENT_MAX_DEPTH`（默认 2）。根线程派生的子代理是 1 层，
//!   子代理再派生的是 2 层；更深直接 [`SubAgentError::Depth`]。
//!
//! ## 内存模式
//!
//! `spawn_run` 只在有数据库时装配真实 spawner（见 `conversation.rs`）。没有数据库
//! 时用 [`FakeSubAgentSpawner`]：工具面形状不变，但不会真的跨线程协调——内存存储
//! 的生命周期跟进程绑定，"后台子回合"没有可恢复的语义。

use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::subagent::{
    ParentScope, SubAgentDirective, SubAgentError, SubAgentHandle, SubAgentHub, SubAgentSpawner,
    SubAgentSpec, WaitOutcome,
};
use roostbot_core::{CheckpointWrite, RunId, SubAgentCheckpoint, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Frame, Notification, Thread, TurnStatus};
use roostbot_store::{
    InboxKind, NewInboxItem, NewSubAgent, SubAgentRecord, SubAgentStatus, SubAgentStoreError,
    ThreadEvent,
};

pub use roostbot_core::subagent::{SUBAGENTS_DIR, subagent_work_dir};

use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

/// 每个父线程允许的在跑子代理数（默认 3）。
pub const MAX_CONCURRENCY_ENV: &str = "ROOSTBOT_SUBAGENT_MAX_CONCURRENCY";
/// 子代理递归深度上限（默认 2 层）。
pub const MAX_DEPTH_ENV: &str = "ROOSTBOT_SUBAGENT_MAX_DEPTH";
/// 默认并发上限。
pub const DEFAULT_MAX_CONCURRENCY: u32 = 3;
/// 默认递归深度上限。
pub const DEFAULT_MAX_DEPTH: u32 = 2;
/// hub 退役后回落到读存储的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 完成通知的后台等待上限（引擎卡死时的兜底；正常回合远小于它）。
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(6 * 3600);
/// 收口时给**展示转发任务**的宽限（PR #308 review（issue #306））。
///
/// 内容帧正常随子 run 的 `turn_completed` 帧瞬间发完；这里只等一个很小的上限，
/// 超时直接取消转发，登记终态 / 唤醒父回合因此永远不会被展示路径拖住。取 2s
/// 而不是无界等待：卡住的唯一已知原因是转发订阅 `Lagged` 丢帧，丢帧后内容展示
/// 本来就不完整，及时收工比继续等更有用。
const RELAY_GRACE: Duration = Duration::from_secs(2);
/// 收口时读「回合终态词」的上限（PR #308 review）。
///
/// 这次读库发生在 `finish()` **之前**（终态帧要先于登记终态发出）；DB 卡住时
/// 不能反过来把登记终态与父回合唤醒一起拖住，所以给它一个很短的上限，超时退回
/// 登记表自己的词表。读错了只影响卡片文案（cancelled vs interrupted），不影响
/// 任何执行或存储事实。
const TERMINAL_ENRICH_TIMEOUT: Duration = Duration::from_secs(1);

/// 两条硬上限（可配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubAgentLimits {
    pub max_concurrency: u32,
    pub max_depth: u32,
}

impl Default for SubAgentLimits {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

impl SubAgentLimits {
    /// 从环境变量读；非法值（空/0/非数字）退回默认值——配置写错不该让服务起不来。
    #[must_use]
    pub fn from_env() -> Self {
        let concurrency = std::env::var(MAX_CONCURRENCY_ENV).ok();
        let depth = std::env::var(MAX_DEPTH_ENV).ok();
        Self::parse(concurrency.as_deref(), depth.as_deref())
    }

    /// 纯解析（可测试，不碰进程环境）。
    #[must_use]
    pub fn parse(concurrency: Option<&str>, depth: Option<&str>) -> Self {
        let positive = |raw: Option<&str>, default: u32| {
            raw.and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|value| *value > 0)
                .unwrap_or(default)
        };
        Self {
            max_concurrency: positive(concurrency, DEFAULT_MAX_CONCURRENCY),
            max_depth: positive(depth, DEFAULT_MAX_DEPTH),
        }
    }
}

/// `spawn` 时一次性确定的卡片信息（issue #306 的 `subagent_started` 帧）。
///
/// 只放"起跑那一刻才知道、之后不会再变"的展示字段：agent 名从 handle 派生，
/// 父子 run/thread id 从 `watch` 的参数拿。`send` / `resume` 起的新回合不发
/// `subagent_started`（卡片已经在），所以它们传 `None`。
#[derive(Debug, Clone)]
struct SubAgentCard {
    /// 解析后的角色预设名（未知 / 没给是空串）。
    role: String,
    /// 子线程标题（任务首行截断）。
    title: String,
    /// 触发 spawn 的模型工具调用 id（非工具路径是空串）。
    tool_call_id: String,
}

/// 真实的 spawner：一个 `AppState` 句柄 + 两条上限。
///
/// `AppState` 不是 `Debug`（里面有 `dyn ModelFactory`），手写一个够用的实现。
#[derive(Clone)]
pub struct RealSubAgentSpawner {
    state: AppState,
    limits: SubAgentLimits,
}

impl std::fmt::Debug for RealSubAgentSpawner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealSubAgentSpawner")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl RealSubAgentSpawner {
    #[must_use]
    pub fn new(state: AppState, limits: SubAgentLimits) -> Self {
        Self { state, limits }
    }

    /// 默认上限（读环境变量）。
    #[must_use]
    pub fn from_state(state: AppState) -> Self {
        Self::new(state, SubAgentLimits::from_env())
    }

    #[must_use]
    pub const fn limits(&self) -> SubAgentLimits {
        self.limits
    }

    /// 父线程的 `(owner, bot_id, workspace_id)`。
    async fn parent_facts(&self, parent: ParentScope) -> Result<(String, Thread), SubAgentError> {
        let stored = self
            .state
            .stores
            .thread
            .load(parent.thread_id)
            .await
            .map_err(|err| SubAgentError::Spawn(format!("读父线程失败: {err}")))?;
        let thread = stored
            .thread
            .ok_or_else(|| SubAgentError::Spawn("父线程不存在".to_owned()))?;
        let owner = self
            .state
            .stores
            .thread
            .owner(parent.thread_id)
            .await
            .map_err(|err| SubAgentError::Spawn(format!("读父线程归属失败: {err}")))?
            .ok_or_else(|| SubAgentError::Spawn("父线程没有 owner".to_owned()))?;
        Ok((owner, thread))
    }

    /// 深度 = 父线程自己的登记深度 + 1（父线程不是子代理就是 1）。
    async fn depth_of(&self, parent_thread_id: ThreadId) -> Result<u32, SubAgentError> {
        let record = self
            .state
            .stores
            .subagent
            .by_thread(parent_thread_id)
            .await
            .map_err(|err| SubAgentError::Spawn(format!("读子代理登记失败: {err}")))?;
        Ok(record.map_or(1, |record| record.depth.saturating_add(1)))
    }

    /// 父回合的 run：优先在跑的，其次按 turn 反查（父回合可能刚结束）。
    async fn parent_run(&self, parent: ParentScope) -> Option<RunId> {
        match self.state.stores.thread.running_run(parent.thread_id).await {
            Ok(Some(run_id)) => return Some(run_id),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "读父线程在跑回合失败"),
        }
        self.state
            .stores
            .thread
            .run_for_turn(parent.thread_id, parent.turn_id)
            .await
            .ok()
            .flatten()
            .map(|run| run.run_id)
    }

    async fn record_for(&self, handle: &SubAgentHandle) -> Result<SubAgentRecord, SubAgentError> {
        self.state
            .stores
            .subagent
            .by_thread(handle.thread_id)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?
            .ok_or_else(|| SubAgentError::Unknown(handle.id.clone()))
    }

    /// 该 turn 的终态；仍在跑（或还查不到）时返回 `None`。
    async fn terminal_status(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: TurnId,
    ) -> Result<Option<TurnStatus>, SubAgentError> {
        match self
            .state
            .stores
            .thread
            .running_run(thread_id)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?
        {
            Some(current) if current == run_id => return Ok(None),
            Some(_) | None => {}
        }
        let run = self
            .state
            .stores
            .thread
            .run_for_turn(thread_id, turn_id)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?;
        Ok(run.map(|run| run.status))
    }

    /// 最后一次已完成 `agent_message` 的正文（没有就空串）。
    async fn summary_of(&self, thread_id: ThreadId) -> String {
        match self.state.stores.thread.load(thread_id).await {
            Ok(stored) => stored
                .items
                .iter()
                .rev()
                .find_map(|item| match &item.kind {
                    ItemKind::AgentMessage { text }
                        if item.status == ItemStatus::Completed && !text.is_empty() =>
                    {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%thread_id, error = %err, "读子代理历史失败");
                String::new()
            }
        }
    }

    /// 等一个具体回合到终态。
    ///
    /// 先读存储（已结束直接答）→ 再订阅 RunHub 等 `turn_completed` →
    /// hub 退役则短间隔读存储。`timeout = None` 一直等（由工具层给上限）。
    async fn wait_for_turn(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: TurnId,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, SubAgentError> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.terminal_status(thread_id, run_id, turn_id).await? {
                return self.outcome(thread_id, status).await;
            }
            let remaining = timeout.map(|timeout| timeout.saturating_sub(started.elapsed()));
            if remaining == Some(Duration::ZERO) {
                return Ok(WaitOutcome::TimedOut);
            }

            if let Some(subscription) = self.state.runs.subscribe(run_id, None) {
                let (replay, mut receiver) = (subscription.replay, subscription.live);
                // 回放里可能已经有终态（spawn 先落库、调用方才 subscribe）。
                if let Some(status) = replay
                    .iter()
                    .find_map(|frame| terminal_of_frame(frame, turn_id))
                {
                    self.await_persisted(thread_id, turn_id).await;
                    return self.outcome(thread_id, status).await;
                }
                let wait = async {
                    loop {
                        match receiver.recv().await {
                            Ok(frame) => {
                                if let Some(status) = terminal_of_frame(&frame, turn_id) {
                                    return Some(status);
                                }
                            }
                            // 通道关闭（run 已退役）：回到存储轮询。
                            Err(_) => return None,
                        }
                    }
                };
                let status = match remaining {
                    Some(budget) => match tokio::time::timeout(budget, wait).await {
                        Ok(status) => status,
                        Err(_) => return Ok(WaitOutcome::TimedOut),
                    },
                    None => wait.await,
                };
                if let Some(status) = status {
                    self.await_persisted(thread_id, turn_id).await;
                    return self.outcome(thread_id, status).await;
                }
                // 通道关闭但存储还没写终态：让出一拍再查，别空转。
                tokio::time::sleep(POLL_INTERVAL).await;
            } else {
                // hub 里没有这个 run（进程重启 / 超过保留期）：轮询存储。
                let sleep = remaining.map_or(POLL_INTERVAL, |budget| budget.min(POLL_INTERVAL));
                tokio::time::sleep(sleep).await;
            }
        }
    }

    /// 等 `TurnFinished` 真正落库（item 先写、终态后写）。
    ///
    /// RunHub 的 `turn_completed` 帧可能早于写库任务排空；`summary_of` 若此刻
    /// 读历史会拿到半截（甚至没有 item）。这里只等终态落库这一个信号，最多 1s，
    /// 超时也继续（宁可给出空摘要，不挂住调用方）。
    async fn await_persisted(&self, thread_id: ThreadId, turn_id: TurnId) {
        for _ in 0..100 {
            match self
                .state
                .stores
                .thread
                .run_for_turn(thread_id, turn_id)
                .await
            {
                Ok(Some(run)) if run.status != TurnStatus::Running => return,
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(%thread_id, error = %err, "读回合终态失败");
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn outcome(
        &self,
        thread_id: ThreadId,
        status: TurnStatus,
    ) -> Result<WaitOutcome, SubAgentError> {
        Ok(match status {
            TurnStatus::Running => WaitOutcome::TimedOut,
            TurnStatus::Completed => WaitOutcome::Completed {
                summary: self.summary_of(thread_id).await,
            },
            TurnStatus::Cancelled => WaitOutcome::Failed {
                error: "子代理已取消".to_owned(),
            },
            TurnStatus::Interrupted => WaitOutcome::Failed {
                error: "子代理被中断".to_owned(),
            },
            TurnStatus::Failed => WaitOutcome::Failed {
                error: "子代理回合失败".to_owned(),
            },
        })
    }

    fn finish_status(outcome: &WaitOutcome) -> SubAgentStatus {
        match outcome {
            WaitOutcome::Completed { .. } => SubAgentStatus::Completed,
            WaitOutcome::Failed { .. } => SubAgentStatus::Failed,
            WaitOutcome::TimedOut => SubAgentStatus::Running,
        }
    }

    fn outcome_text(outcome: &WaitOutcome) -> Option<String> {
        match outcome {
            WaitOutcome::Completed { summary } => Some(summary.clone()),
            WaitOutcome::Failed { error } => Some(error.clone()),
            WaitOutcome::TimedOut => None,
        }
    }

    /// 收口时写断点：水位 + 结案报告（issue #190）。
    ///
    /// 顺序与"谁覆盖谁"是这段的全部内容：
    ///
    /// 1. **先写水位，再写登记终态**。反过来的话，`resume` 可能看到"已结束 + 断点还空"
    ///    这个中间态，把可续跑的子代理判成 `Finished`；
    /// 2. **本回合的报告以子代理自己写的为准**（`report_to`），本回合没写才用最后一条
    ///    `agent_message` 兜底。上一回合的报告在 `reopen` 时已经清掉，所以"这里有没有
    ///    报告"问的就是本回合；
    /// 3. 无论报告来自谁，`status` 都改成**真实终态**（`report_to` 写的永远是
    ///    `completed`，它不知道回合最后是失败还是被取消）；
    /// 4. 读断点失败不能当成"没有报告"：那会用兜底覆盖掉子代理自己的报告。
    async fn write_watermark(
        &self,
        handle: &SubAgentHandle,
        turn_id: TurnId,
        status: SubAgentStatus,
        text: Option<&str>,
    ) {
        let item_seq = match self
            .state
            .stores
            .thread
            .load_tail(handle.thread_id, 1)
            .await
        {
            Ok(stored) => stored
                .items
                .iter()
                .filter_map(|item| item.seq)
                .max()
                .map_or(0_i64, |seq| i64::try_from(seq).unwrap_or(i64::MAX)),
            Err(err) => {
                tracing::warn!(name = %handle.id, error = %err, "读子代理历史失败，水位记 0");
                0
            }
        };
        let saved = self
            .state
            .stores
            .subagent
            .save_checkpoint(
                &handle.id,
                CheckpointWrite {
                    turn_id: Some(turn_id),
                    item_seq: Some(item_seq),
                    artifacts: None,
                    report: None,
                    goal: None,
                    constraints: None,
                },
            )
            .await;
        if let Err(err) = saved {
            tracing::warn!(name = %handle.id, error = %err, "写子代理断点水位失败");
            return;
        }
        let existing = match self.state.stores.subagent.checkpoint(&handle.id).await {
            Ok(checkpoint) => checkpoint,
            Err(err) => {
                // 读不到就什么都别写：兜底报告会把子代理自己写的报告覆盖掉。
                tracing::warn!(name = %handle.id, error = %err, "读子代理断点失败，跳过结案报告");
                return;
            }
        };
        let report = match existing.and_then(|checkpoint| checkpoint.report) {
            // 子代理自己汇报过：保留正文 / 产物 / 发现，只把状态改成真实终态。
            Some(mut report) => {
                status.as_str().clone_into(&mut report.status);
                report
            }
            None => roostbot_core::SubAgentReport::new(text.unwrap_or("（没有结论）"))
                .with_status(status.as_str()),
        };
        if let Err(err) = self
            .state
            .stores
            .subagent
            .save_checkpoint(&handle.id, CheckpointWrite::report(&report))
            .await
        {
            tracing::warn!(name = %handle.id, error = %err, "写子代理结案报告失败");
        }
    }

    /// 把子代理身份写进子线程的 `settings.metadata.subagent`（issue #190）。
    ///
    /// 三个消费者都从这里取：会话 system 的角色段、`spawn_run` 的工具面收窄、
    /// 文件工具与执行面的独立目录。
    ///
    /// **先建目录、再写元数据**：反过来会留下一个"元数据指向不存在目录"的中间态
    /// （文件工具与 `run_command` 全部因为 cwd 不存在而失败）。目录建不出来时把
    /// `dir` 留空——那正是"没有独立目录"的既有语义，子代理退回工作区根上跑。
    async fn stamp_subagent_meta(
        &self,
        thread_id: ThreadId,
        workspace_id: roostbot_core::WorkspaceId,
        role: &str,
        work_dir: &str,
    ) {
        let ready_dir = self
            .ensure_work_dir(thread_id, workspace_id, work_dir)
            .await;
        let mut settings = match self.state.stores.thread.load_thread(thread_id).await {
            Ok(Some(thread)) => thread.settings,
            Ok(None) => ThreadSettings::default(),
            Err(err) => {
                tracing::warn!(%thread_id, error = %err, "读子线程设置失败，跳过子代理身份");
                return;
            }
        };
        let mut metadata = settings.metadata.take().unwrap_or_default();
        metadata.subagent = Some(roostbot_protocol::SubAgentThreadMeta::new(role, ready_dir));
        settings.metadata = Some(metadata);
        if let Err(err) = self
            .state
            .stores
            .thread
            .set_settings(thread_id, settings)
            .await
        {
            tracing::warn!(%thread_id, error = %err, "写子代理身份失败");
        }
    }

    /// 建子代理的工作目录。成功返回 `work_dir`，失败/跳过返回空串（= 用工作区根）。
    async fn ensure_work_dir(
        &self,
        thread_id: ThreadId,
        workspace_id: roostbot_core::WorkspaceId,
        work_dir: &str,
    ) -> String {
        if work_dir.is_empty() {
            return String::new();
        }
        let Ok(Some(workspace)) = self.state.stores.workspace.get(workspace_id).await else {
            tracing::warn!(%thread_id, "读工作区失败，子代理不设独立目录");
            return String::new();
        };
        let dir = self.state.workspace_root(&workspace).join(work_dir);
        if let Err(err) = crate::routes::workspaces::ensure_dir(&dir) {
            tracing::warn!(
                %thread_id,
                dir = %dir.display(),
                error = %err,
                "建子代理工作目录失败，退回工作区根"
            );
            return String::new();
        }
        work_dir.to_owned()
    }

    /// 后台等终态 → 登记终态 + 通知父线程。`send` / `resume` 起的回合也走这里。
    ///
    /// `card` 只在 `spawn` 时给出：它决定是否发 `subagent_started`（issue #306）。
    ///
    /// ## 展示路径与登记路径解耦（PR #308 review（issue #306））
    ///
    /// 起跑帧（started / running）在这里**同步**发；内容转发（工具 / 正文）是
    /// 独立 `tokio::spawn` 任务。登记终态与唤醒父回合**绝不**无界等待转发：
    /// 转发只是卡片展示，若它因 `Lagged` 丢掉终态帧而卡在 `recv()`，旧实现的
    /// `join!` 会让子代理一直停在 `running`（直到 6h 兜底超时），而子回合其实
    /// 早已结束。现在只给转发一个很小的有界宽限（[`RELAY_GRACE`]），超时直接
    /// 取消，再发终态帧、写登记、唤醒父回合。
    fn watch(
        &self,
        handle: SubAgentHandle,
        run_id: RunId,
        turn_id: TurnId,
        card: Option<SubAgentCard>,
    ) {
        let spawner = self.clone();
        tokio::spawn(async move {
            let parent_run = spawner
                .parent_run(ParentScope {
                    thread_id: handle.parent_thread_id,
                    turn_id: handle.parent_turn_id,
                })
                .await;
            // 起跑帧同步发（内部先订阅子 run），内容转发交给独立任务。
            let mut relay = spawner.start_relay(parent_run, &handle, run_id, card.as_ref());
            let outcome = spawner
                .wait_for_turn(handle.thread_id, run_id, turn_id, Some(NOTIFY_TIMEOUT))
                .await
                .unwrap_or_else(|err| WaitOutcome::Failed {
                    error: err.to_string(),
                });
            let status = Self::finish_status(&outcome);
            if status == SubAgentStatus::Running {
                // 兜底超时（引擎卡死）：不写终态，让调用方还能再 wait。
                // 转发任务也一并收掉：它只服务本次展示，不该在后台挂 6h。
                if let Some(relay) = relay.take() {
                    relay.abort();
                }
                return;
            }
            let text = Self::outcome_text(&outcome);
            // issue #190：**先**写断点（水位 + 结案报告），**再**写登记终态。
            //
            // 顺序是实质而不是风格：只要登记还是 `running`，`send` / `resume` 都会被
            // 挡住；反过来则存在一个窗口——调用方看到终态、`reopen` 把登记改回
            // `running` 并清掉报告，而本函数随后才写断点，于是把**旧回合**的
            // `turn_id` / `item_seq` 与旧结论盖到新回合的断点上。
            spawner
                .write_watermark(&handle, turn_id, status, text.as_deref())
                .await;
            // 有界宽限：内容帧通常随 `turn_completed` 帧瞬间发完，这里只给一个
            // 很小的上限，保证终态帧排在子内容帧之后，又不让展示路径拖住登记。
            // 超时则取消转发并等它真正退出，迟到的内容帧不能再出现在终态之后。
            if let Some(mut relay) = relay
                && tokio::time::timeout(RELAY_GRACE, &mut relay).await.is_err()
            {
                relay.abort();
                // 等任务真的退出：`abort` 只在下一个 await 点生效，不等的话
                // 可能还有一帧内容落在终态帧之后。
                let _ = relay.await;
                tracing::debug!(name = %handle.id, "子代理内容转发未在宽限内结束，已取消");
            }
            // issue #306/#308 review：终态帧必须在 `finish()` **之前**发——
            // 否则 `send` / `resume` 可能在 finish 之后立刻起新 run，而旧回合的
            // 终态帧后到，会把新卡片覆盖回旧状态。
            spawner
                .emit_terminal_frames(
                    &handle,
                    parent_run,
                    run_id,
                    turn_id,
                    status,
                    text.as_deref(),
                )
                .await;
            if let Err(err) = spawner
                .state
                .stores
                .subagent
                .finish(&handle.id, status, text.as_deref())
                .await
            {
                tracing::warn!(name = %handle.id, error = %err, "写子代理终态失败");
            }
            // issue #81：等这个子 run 的父回合已经 park，把等待置 ready 并尽力
            // 立刻唤醒（跨进程 / 父进程已死的情况由 worker 的 run_waker 兜底）。
            let wait_outcome = match status {
                SubAgentStatus::Completed => crate::run_waits::OUTCOME_COMPLETED,
                SubAgentStatus::Failed => crate::run_waits::OUTCOME_FAILED,
                SubAgentStatus::Cancelled => crate::run_waits::OUTCOME_CANCELLED,
                SubAgentStatus::Running => return,
            };
            if let Err(err) = crate::run_waits::child_finished(
                &spawner.state,
                run_id,
                wait_outcome,
                text.as_deref(),
            )
            .await
            {
                tracing::warn!(name = %handle.id, error = %err, "唤醒等待中的父回合失败");
            }
            // `DELETE /subagents/{name}` 已经在父线程里移除了它：不再补一条通知。
            match spawner.state.stores.subagent.get(&handle.id).await {
                Ok(None) => return,
                Ok(Some(_)) => {}
                Err(err) => tracing::warn!(name = %handle.id, error = %err, "回查子代理登记失败"),
            }
            spawner
                .notify_parent(
                    &handle,
                    status,
                    text.clone().unwrap_or_default(),
                    parent_run,
                )
                .await;
        });
    }

    /// 子代理在父线程上的稳定标识（前端按它归组卡片）：`task:<sa-id>`。
    fn agent_label(handle: &SubAgentHandle) -> String {
        format!("task:{}", handle.id)
    }

    /// 订阅子 run、同步发**起跑帧**，再把**内容**转发交给独立任务（issue #306）。
    ///
    /// 先订阅、再发 `subagent_started` / `subagent_status{running}`，保证 started
    /// 先于任何转发的内容帧。返回 `None` 表示这条展示路径不可用（没有父 run /
    /// 父子 hub 已退役 / 订阅不到），调用方不必等任何东西。
    fn start_relay(
        &self,
        parent_run: Option<RunId>,
        handle: &SubAgentHandle,
        run_id: RunId,
        card: Option<&SubAgentCard>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let Some(parent_run) = parent_run else {
            tracing::debug!(
                name = %handle.id,
                parent = %handle.parent_thread_id,
                "父线程没有可用的 run，跳过子代理实时帧转发"
            );
            return None;
        };
        let Some(subscription) = self.state.runs.subscribe(run_id, None) else {
            tracing::debug!(
                name = %handle.id,
                %run_id,
                "子代理 run 不在帧总线上，跳过实时帧转发（刷新走子线程历史）"
            );
            return None;
        };
        let agent = Self::agent_label(handle);
        // started 只在 spawn 的回合出现；先发它，再发 running。
        if let Some(card) = card {
            let started = Notification::SubAgentStarted {
                agent: agent.clone(),
                parent_run_id: parent_run,
                child_thread_id: handle.thread_id,
                child_run_id: run_id,
                role: card.role.clone(),
                title: card.title.clone(),
                tool_call_id: card.tool_call_id.clone(),
            };
            if self.state.runs.emit_live(parent_run, started).is_none() {
                tracing::debug!(%parent_run, "父 run 已离开帧总线，跳过子代理实时帧转发");
                return None;
            }
        }
        let running = Notification::SubAgentStatus {
            agent: agent.clone(),
            parent_run_id: parent_run,
            status: "running".to_owned(),
            error: None,
        };
        if self.state.runs.emit_live(parent_run, running).is_none() {
            tracing::debug!(%parent_run, "父 run 已离开帧总线，跳过子代理实时帧转发");
            return None;
        }

        let spawner = self.clone();
        let name = handle.id.clone();
        let mut live = subscription.live;
        let replay = subscription.replay;
        Some(tokio::spawn(async move {
            spawner
                .relay_child_frames(parent_run, &agent, &name, replay, &mut live)
                .await;
        }))
    }

    /// 内容转发任务：把子 run 的上下文帧投影到父 run（issue #306）。
    ///
    /// 只发内容（工具 / 正文），不发起跑帧（[`Self::start_relay`] 已同步发过），
    /// 也不发终态帧（`watch` 在登记前统一发）。因此本任务**从不**触碰登记表或
    /// 唤醒父回合：展示路径变慢/失败不能影响子代理收口（PR #308 review（issue #306））。
    ///
    /// `Lagged` 直接收工：丢帧说明父卡片已经跟不上，继续等只会白占订阅；终态与
    /// 刷新恢复不依赖这里。
    async fn relay_child_frames(
        &self,
        parent_run: RunId,
        agent: &str,
        name: &str,
        replay: Vec<Frame>,
        live: &mut tokio::sync::broadcast::Receiver<Frame>,
    ) {
        // 先补订阅前的回放（子回合可能在 `watch` 订阅之前就已经开始出帧），再转实时。
        for frame in replay {
            if !self.forward_frame(parent_run, agent, &frame.notification) {
                return;
            }
            if is_child_terminal(&frame.notification) {
                return;
            }
        }
        loop {
            match live.recv().await {
                Ok(frame) => {
                    if !self.forward_frame(parent_run, agent, &frame.notification) {
                        return;
                    }
                    if is_child_terminal(&frame.notification) {
                        return;
                    }
                }
                // 慢订阅者：丢掉的是**父卡片**的中间帧，子代理本身不受影响。
                // 不再重试：继续等只会让这个展示任务一直挂着（终态由 `watch` 发）。
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        %name,
                        skipped,
                        "子代理帧订阅落后，停止内容转发（终态与刷新恢复不依赖它）"
                    );
                    return;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// 把一条子帧投影成父帧并发出。父 run 通道已退役时返回 `false`（收尾）。
    fn forward_frame(&self, parent_run: RunId, agent: &str, notification: &Notification) -> bool {
        subagent_notification(agent, parent_run, notification).is_none_or(|notification| {
            self.state
                .runs
                .emit_live(parent_run, notification)
                .is_some()
        })
    }

    /// 子回合终态 → 父 run 的 `subagent_status` + `subagent_done`（issue #306）。
    ///
    /// `status` 是登记表词表（completed / failed / cancelled）；线上的
    /// `subagent_status.status` 用**回合**词表，多出 `interrupted`（审批插话），
    /// 父会话里因此能区分"被取消"和"被打断"。
    async fn emit_terminal_frames(
        &self,
        handle: &SubAgentHandle,
        parent_run: Option<RunId>,
        run_id: RunId,
        turn_id: TurnId,
        status: SubAgentStatus,
        summary: Option<&str>,
    ) {
        let Some(parent_run) = parent_run else {
            return;
        };
        let agent = Self::agent_label(handle);
        // 先算好 status word 与 usage，再一次发两帧（PR #308 review（issue #306））：
        // 终态帧在任何登记表写入之前就位，`send` / `resume` 不会在"旧回合终态帧
        // 还没发、登记已经变成终态"的窗口里起新 run。
        //
        // 读库有上限：`finish()` 还排在这后面，慢读不能把登记终态与父回合唤醒
        // 一起拖住（超时退回登记表词表，只影响卡片文案）。
        let status_word = if let Ok(word) = tokio::time::timeout(
            TERMINAL_ENRICH_TIMEOUT,
            self.child_status_word(handle.thread_id, turn_id, status),
        )
        .await
        {
            word
        } else {
            tracing::warn!(
                name = %handle.id,
                "子代理终态状态词读取超时，退回登记表词表"
            );
            status.as_str()
        };
        let usage = self.child_usage(run_id, turn_id);
        let status_frame = Notification::SubAgentStatus {
            agent: agent.clone(),
            parent_run_id: parent_run,
            status: status_word.to_owned(),
            error: (status != SubAgentStatus::Completed)
                .then(|| summary.unwrap_or_default().to_owned()),
        };
        if self
            .state
            .runs
            .emit_live(parent_run, status_frame)
            .is_none()
        {
            return;
        }
        let done = Notification::SubAgentDone {
            agent,
            parent_run_id: parent_run,
            status: status.as_str().to_owned(),
            summary: summary.unwrap_or_default().to_owned(),
            usage,
        };
        self.state.runs.emit_live(parent_run, done);
    }

    /// 父卡片上的状态词：优先用回合终态（能区分 cancelled / interrupted），
    /// 查不到时退回登记表词表。
    async fn child_status_word(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
        status: SubAgentStatus,
    ) -> &'static str {
        match self
            .state
            .stores
            .thread
            .run_for_turn(thread_id, turn_id)
            .await
            .ok()
            .flatten()
            .map(|run| run.status)
        {
            Some(TurnStatus::Completed) => "completed",
            Some(TurnStatus::Failed) => "failed",
            Some(TurnStatus::Cancelled) => "cancelled",
            Some(TurnStatus::Interrupted) => "interrupted",
            Some(TurnStatus::Running) | None => status.as_str(),
        }
    }

    /// 子回合 `turn_completed` 帧里的用量（`subagent_done.usage`）。
    ///
    /// hub 有 300s 保留期，`watch` 在终态后立刻读，正常都能拿到；拿不到就不写
    /// 字段（客户端按未知处理，不伪造 0）。
    fn child_usage(&self, run_id: RunId, turn_id: TurnId) -> Option<roostbot_core::Usage> {
        self.state
            .runs
            .subscribe(run_id, None)?
            .replay
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::TurnCompleted {
                    turn_id: completed,
                    usage,
                    ..
                } if *completed == turn_id => usage.clone(),
                _ => None,
            })
    }

    /// 父线程写一条完成通知（items 是真相；RunHub 只是传输层）。
    async fn notify_parent(
        &self,
        handle: &SubAgentHandle,
        status: SubAgentStatus,
        summary: String,
        parent_run: Option<RunId>,
    ) {
        let Some(run_id) = parent_run else {
            tracing::warn!(
                name = %handle.id,
                parent = %handle.parent_thread_id,
                "父线程没有可用的 run，跳过子代理完成通知"
            );
            return;
        };
        let item = Item {
            seq: None,
            id: ItemId::now(),
            turn_id: handle.parent_turn_id,
            status: if status == SubAgentStatus::Completed {
                ItemStatus::Completed
            } else {
                ItemStatus::Failed
            },
            kind: ItemKind::SubAgentResult {
                child_thread_id: handle.thread_id,
                status: status.as_str().to_owned(),
                summary,
            },
        };
        if let Err(err) = self
            .state
            .stores
            .thread
            .append(
                handle.parent_thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: item.clone(),
                },
            )
            .await
        {
            tracing::warn!(name = %handle.id, error = %err, "子代理完成通知落库失败");
            return;
        }
        // 父回合若还在跑，SSE 订阅者应当立刻看到这条 item。
        self.state
            .runs
            .emit_live(run_id, Notification::ItemCompleted { item });
    }

    fn map_api(err: &ApiError) -> SubAgentError {
        SubAgentError::Transport(err.detail().to_owned())
    }

    fn map_store(err: SubAgentStoreError) -> SubAgentError {
        match err {
            SubAgentStoreError::Full { limit } => SubAgentError::Limit {
                limit: usize::try_from(limit).unwrap_or(usize::MAX),
            },
            SubAgentStoreError::Running(name) => {
                SubAgentError::Transport(format!("子代理仍在运行，先等它结束: {name}"))
            }
            SubAgentStoreError::NotFound(name) => SubAgentError::Unknown(name),
            SubAgentStoreError::Duplicate(name) => {
                SubAgentError::Spawn(format!("子代理已登记: {name}"))
            }
            SubAgentStoreError::Store(err) => SubAgentError::Spawn(err.to_string()),
        }
    }
}

/// `resume` 回合的开场白：把断点里的现场重新讲一遍（issue #190 第 1 条）。
///
/// 为什么是"讲一遍现场"而不是"重放历史"：历史本来就在子线程的 items 里
/// （ADR 0006 / 0008），引擎每回合都会投影出来。这里补的是断点独有的三样——
/// **上次做到哪儿**（水位）、**上次给父线程的结论与产物**、**现在的目标与约束**。
/// 少了它们，子代理会从头再查一遍；有了它们，它接着往下做。
#[must_use]
fn resume_prompt(checkpoint: &SubAgentCheckpoint) -> String {
    let mut text = String::from("【续跑】接着上次的工作继续。\n");
    if let Some(turn_id) = checkpoint.turn_id {
        text.push_str(&format!(
            "上次跑到回合 {turn_id}（历史里已有这些内容，不要重做）。\n"
        ));
    } else {
        text.push_str("历史里已有上次的全部内容，不要重做。\n");
    }
    if let Some(goal) = checkpoint.goal.as_deref().map(str::trim)
        && !goal.is_empty()
    {
        text.push_str("当前目标：");
        text.push_str(goal);
        text.push('\n');
    }
    if !checkpoint.constraints.is_empty() {
        text.push_str("必须遵守的约束：");
        for constraint in &checkpoint.constraints {
            let constraint = constraint.trim();
            if !constraint.is_empty() {
                text.push_str("\n- ");
                text.push_str(constraint);
            }
        }
        text.push('\n');
    }
    if let Some(report) = &checkpoint.report {
        let summary = report.summary.trim();
        if !summary.is_empty() {
            text.push_str("上次的结论：");
            text.push_str(summary);
            text.push('\n');
        }
        if !checkpoint.artifacts.is_empty() {
            text.push_str("上次产出的文件（相对工作区根）：");
            for artifact in &checkpoint.artifacts {
                text.push_str("\n- ");
                text.push_str(artifact);
            }
            text.push('\n');
        }
        if !report.findings.is_empty() {
            text.push_str("上次的关键发现：");
            for finding in &report.findings {
                text.push_str("\n- ");
                text.push_str(finding);
            }
            text.push('\n');
        }
    }
    text.push_str("继续之前先想清楚还差什么；已经完成的部分不要重做。做完照样用 report_to 汇报。");
    text
}

fn terminal_of_frame(frame: &roostbot_protocol::Frame, turn_id: TurnId) -> Option<TurnStatus> {
    match &frame.notification {
        Notification::TurnCompleted {
            turn_id: completed,
            status,
            ..
        } if *completed == turn_id => Some(*status),
        _ => None,
    }
}

/// 子 run 的一条 turn 帧是不是终态（一个 run 只有一个回合，所以不必比 turn id）。
fn is_child_terminal(notification: &Notification) -> bool {
    matches!(notification, Notification::TurnCompleted { .. })
}

/// 子 run 的帧 → 父 run 上的子代理通知（issue #306）。
///
/// 只投影**卡片需要**的三类：工具调用 / 工具结果、可流式的正文与推理。
/// `turn_started`、心跳、计划、审批、workflow 等子代理内部事实不投影：它们要么
/// 只在子线程里有意义，要么会在父会话里开关不该动的渲染单元。子代理的终态也
/// 不在这里发——`watch` 在子回合落库后统一发 status + done（唯一出口）。
fn subagent_notification(
    agent: &str,
    parent_run_id: RunId,
    notification: &Notification,
) -> Option<Notification> {
    let agent = agent.to_owned();
    match notification {
        Notification::ItemStarted { item } => match &item.kind {
            ItemKind::ToolCall { .. } => Some(Notification::SubAgentToolCall {
                agent,
                parent_run_id,
                item: item.clone(),
            }),
            ItemKind::ToolResult { .. } => Some(Notification::SubAgentToolResult {
                agent,
                parent_run_id,
                item: item.clone(),
            }),
            // 推理是"一次性快照"：start 就把全文放进 `delta`，complete 再收口。
            ItemKind::AgentMessage { .. } | ItemKind::Reasoning { .. } => {
                Some(Notification::SubAgentMessage {
                    agent,
                    parent_run_id,
                    item_id: item.id,
                    kind: item.kind.type_name().to_owned(),
                    phase: "start".to_owned(),
                    delta: text_of(&item.kind),
                })
            }
            _ => None,
        },
        Notification::ItemDelta {
            item_id,
            delta,
            kind,
        } => Some(Notification::SubAgentMessage {
            agent,
            parent_run_id,
            item_id: *item_id,
            kind: kind.clone(),
            phase: "delta".to_owned(),
            delta: delta.clone(),
        }),
        Notification::ItemUpdated { item } | Notification::ItemCompleted { item } => {
            match &item.kind {
                ItemKind::ToolCall { .. } => Some(Notification::SubAgentToolCall {
                    agent,
                    parent_run_id,
                    item: item.clone(),
                }),
                ItemKind::ToolResult { .. } => Some(Notification::SubAgentToolResult {
                    agent,
                    parent_run_id,
                    item: item.clone(),
                }),
                ItemKind::AgentMessage { .. } | ItemKind::Reasoning { .. } => {
                    Some(Notification::SubAgentMessage {
                        agent,
                        parent_run_id,
                        item_id: item.id,
                        kind: item.kind.type_name().to_owned(),
                        phase: "complete".to_owned(),
                        delta: text_of(&item.kind),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// 文本类 item 的正文（`agent_message` / `reasoning` 之外没有）。
fn text_of(kind: &ItemKind) -> String {
    match kind {
        ItemKind::AgentMessage { text } | ItemKind::Reasoning { text } => text.clone(),
        _ => String::new(),
    }
}

/// 任务描述 → 线程标题（列表里能看出这个子代理在干什么）。
fn title_for(task: &str) -> String {
    let first_line = task.lines().next().unwrap_or("").trim();
    let mut title: String = first_line.chars().take(40).collect();
    if title.is_empty() {
        title.push_str("子代理");
    }
    title
}

#[async_trait]
impl SubAgentSpawner for RealSubAgentSpawner {
    async fn spawn(
        &self,
        parent: ParentScope,
        spec: SubAgentSpec,
    ) -> Result<SubAgentHandle, SubAgentError> {
        let (owner, parent_thread) = self.parent_facts(parent).await?;

        // 深度先判：超限不该在数据库里留下任何行。
        let depth = self.depth_of(parent.thread_id).await?;
        if depth > self.limits.max_depth {
            return Err(SubAgentError::Depth {
                max_depth: self.limits.max_depth,
            });
        }

        // 并发预检（真正的硬约束在登记表的唯一索引上；这里只是让超限时
        // 不留下一个白建出来的子线程）。
        let running = self
            .state
            .stores
            .subagent
            .list_by_parent(parent.thread_id, &owner)
            .await
            .map_err(|err| SubAgentError::Spawn(err.to_string()))?
            .into_iter()
            .filter(|record| record.status == SubAgentStatus::Running)
            .count();
        if running >= usize::try_from(self.limits.max_concurrency).unwrap_or(usize::MAX) {
            return Err(SubAgentError::Limit {
                limit: usize::try_from(self.limits.max_concurrency).unwrap_or(usize::MAX),
            });
        }

        let name = SubAgentHub::next_id();
        let thread_id = ThreadId::now();
        // issue #190 第 4 条：角色预设。已知角色 → 提示词 + 工具矩阵 + 预载技能；
        // 未知角色（例如交棒路径传的是 bot 的 role 文本）→ 不收窄、不注入，但名字
        // 仍然记在登记行上，`GET /subagents/{name}` 看得到。**不拒绝**是刻意的：
        // 交棒传的是自由文本的角色名，把它当错误会让存量调用方全部失败。
        let role = crate::subagent_roles::resolve(spec.role.as_deref());
        if spec.role.is_some() && role.is_none() {
            tracing::debug!(
                role = ?spec.role,
                "子代理角色不在预设目录里，按不收窄处理"
            );
        }
        let role_name = role.map_or_else(String::new, |preset| preset.name.clone());
        // 子代理默认与被派活的主会话共享工作区：文件工具直接落在工作区根，
        // 父代理不需要再从 `.subagents/<name>` 复制产物。需要隔离的部署可以显式
        // 打开 `ROOSTBOT_SUBAGENT_ISOLATED=1`，回到 issue #190 的私有目录。
        let work_dir = if subagent_isolation_enabled() {
            subagent_work_dir(&name)
        } else {
            String::new()
        };
        let title = title_for(&spec.task);

        let child = Thread {
            id: thread_id,
            workspace_id: parent_thread.workspace_id,
            title: Some(title.clone()),
            parent_thread_id: Some(parent.thread_id),
            // 身份继承：模型、工具面、审批档都由同一个 bot 决定（批次 6b 的窄化）。
            // 交棒（`delegate_to_analyst`）可以在 spec 里显式指定目标身份——那时
            // 子线程跑的是**目标分析师**，不是父线程当前的身份。
            bot_id: spec.bot_id.or(parent_thread.bot_id),
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };
        self.state
            .stores
            .thread
            .create(child, &owner)
            .await
            .map_err(|err| SubAgentError::Spawn(format!("建子线程失败: {err}")))?;

        // 子代理身份写进线程设置（`create` 不碰 settings，所以是单独一次写）。
        // 必须在 `start_turn` **之前**：会话 system 与工具面都从它取值。
        self.stamp_subagent_meta(thread_id, parent_thread.workspace_id, &role_name, &work_dir)
            .await;

        let started = match start_turn(
            &self.state,
            StartTurn::user(thread_id, owner.clone(), spec.task),
        )
        .await
        {
            Ok(started) => started,
            Err(err) => return Err(Self::map_api(&err)),
        };

        let record = self
            .state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name: &name,
                    thread_id,
                    parent_thread_id: parent.thread_id,
                    user_id: &owner,
                    parent_turn_id: parent.turn_id,
                    depth,
                    role: spec.role.as_deref(),
                    run_id: started.run_id,
                    turn_id: started.turn_id,
                },
                self.limits.max_concurrency,
            )
            .await;
        let record = match record {
            Ok(record) => record,
            Err(err) => {
                // 竞态下被别人抢满：把刚起的子回合取消，别留孤儿。
                self.state
                    .cancels
                    .cancel_for_turn(thread_id, started.turn_id);
                return Err(Self::map_store(err));
            }
        };

        let handle = SubAgentHandle {
            id: record.name,
            thread_id,
            run_id: started.run_id,
            parent_thread_id: parent.thread_id,
            parent_turn_id: parent.turn_id,
            role: spec.role,
        };
        // issue #306：spawn 的回合发 `subagent_started`（卡片从这一刻出现）；
        // 角色只有这里能拿到**解析后**的预设名，之后 registry 里存的可能是原始文本。
        self.watch(
            handle.clone(),
            started.run_id,
            started.turn_id,
            Some(SubAgentCard {
                role: role_name,
                title,
                tool_call_id: spec.tool_call_id,
            }),
        );
        Ok(handle)
    }

    async fn send(&self, handle: &SubAgentHandle, message: String) -> Result<(), SubAgentError> {
        let record = self.record_for(handle).await?;
        if record.status == SubAgentStatus::Running {
            return Err(SubAgentError::Transport(
                "子代理仍在运行，先等它结束再发消息".to_owned(),
            ));
        }
        let started = start_turn(
            &self.state,
            StartTurn::user(handle.thread_id, record.user_id.clone(), message),
        )
        .await
        .map_err(|err| Self::map_api(&err))?;

        match self
            .state
            .stores
            .subagent
            .reopen(
                &record.name,
                started.run_id,
                started.turn_id,
                self.limits.max_concurrency,
            )
            .await
        {
            Ok(_) => {
                // 新回合不重发 `subagent_started`（卡片已经在），转发路径照常发
                // `subagent_status{running}` 与这一回合的子帧（issue #306）。
                self.watch(handle.clone(), started.run_id, started.turn_id, None);
                Ok(())
            }
            Err(err) => {
                self.state
                    .cancels
                    .cancel_for_turn(handle.thread_id, started.turn_id);
                Err(Self::map_store(err))
            }
        }
    }

    async fn wait(
        &self,
        handle: &SubAgentHandle,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, SubAgentError> {
        let record = self.record_for(handle).await?;
        if record.status.is_terminal() {
            return self.result(handle).await;
        }
        self.wait_for_turn(handle.thread_id, record.run_id, record.turn_id, timeout)
            .await
    }

    async fn close(&self, handle: &SubAgentHandle) -> Result<(), SubAgentError> {
        let record = self
            .state
            .stores
            .subagent
            .by_thread(handle.thread_id)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?;
        let Some(record) = record else {
            // 没登记（或已被 DELETE 移除）：已结束视为成功。
            return Ok(());
        };
        if record.status.is_terminal() {
            return Ok(());
        }
        // 只在真的打到一面在飞 flag 时才算取消；否则（别的副本 / 刚结束）
        // 留给存储的终态回答，close 本身保持幂等。
        self.state
            .cancels
            .cancel_for_turn(handle.thread_id, record.turn_id);
        Ok(())
    }

    async fn result(&self, handle: &SubAgentHandle) -> Result<WaitOutcome, SubAgentError> {
        let record = self.record_for(handle).await?;
        if record.status == SubAgentStatus::Running {
            return Ok(WaitOutcome::TimedOut);
        }
        match record.status {
            SubAgentStatus::Completed => Ok(WaitOutcome::Completed {
                summary: record
                    .summary
                    .clone()
                    .unwrap_or_else(|| "（没有结论）".to_owned()),
            }),
            SubAgentStatus::Failed => Ok(WaitOutcome::Failed {
                error: record
                    .summary
                    .clone()
                    .unwrap_or_else(|| "子代理失败".to_owned()),
            }),
            SubAgentStatus::Cancelled => Ok(WaitOutcome::Failed {
                error: "子代理已取消".to_owned(),
            }),
            SubAgentStatus::Running => Ok(WaitOutcome::TimedOut),
        }
    }

    async fn list(&self, parent_thread_id: ThreadId) -> Result<Vec<SubAgentHandle>, SubAgentError> {
        let owner = self
            .state
            .stores
            .thread
            .owner(parent_thread_id)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?
            .ok_or_else(|| SubAgentError::Unknown(parent_thread_id.to_string()))?;
        let records = self
            .state
            .stores
            .subagent
            .list_by_parent(parent_thread_id, &owner)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?;
        Ok(records
            .into_iter()
            .map(|record| SubAgentHandle {
                id: record.name,
                thread_id: record.thread_id,
                run_id: record.run_id,
                parent_thread_id: record.parent_thread_id,
                parent_turn_id: record.parent_turn_id,
                role: record.role,
            })
            .collect())
    }

    /// `resume`：从断点接着跑（issue #190 第 1 条）。
    ///
    /// 实现是"给同一条子线程**再起一个回合**"，而不是新建线程：
    /// - 历史已经在子线程的 items 里（ADR 0006 / 0008），所以上下文天然恢复；
    /// - 断点提供的是**上次做到哪儿**：目标、约束、产物、上次结论。它们拼成这一
    ///   回合的开场白，让子代理知道"不用重做前面的事"。
    ///
    /// 与 `send` 的区别：`send` 追加调用方给的一句话；`resume` 的开场白是断点
    /// **自动生成**的，调用方不必重述任务。
    async fn resume(&self, handle: &SubAgentHandle) -> Result<SubAgentHandle, SubAgentError> {
        let record = self.record_for(handle).await?;
        if !record.status.is_terminal() {
            return Err(SubAgentError::Running(record.name.clone()));
        }
        let checkpoint = self
            .state
            .stores
            .subagent
            .checkpoint(&record.name)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?
            .unwrap_or_else(|| SubAgentCheckpoint::empty(record.name.clone()));
        if checkpoint.is_empty() {
            // 什么都没记 = 没有可恢复的现场；重起一个回合等于"假装续跑"。
            return Err(SubAgentError::Finished(record.name.clone()));
        }

        let prompt = resume_prompt(&checkpoint);
        let started = start_turn(
            &self.state,
            StartTurn::user(handle.thread_id, record.user_id.clone(), prompt),
        )
        .await
        .map_err(|err| Self::map_api(&err))?;

        let reopened = match self
            .state
            .stores
            .subagent
            .reopen(
                &record.name,
                started.run_id,
                started.turn_id,
                self.limits.max_concurrency,
            )
            .await
        {
            Ok(reopened) => reopened,
            Err(err) => {
                self.state
                    .cancels
                    .cancel_for_turn(handle.thread_id, started.turn_id);
                return Err(Self::map_store(err));
            }
        };
        let resumed = SubAgentHandle {
            id: reopened.name,
            thread_id: reopened.thread_id,
            run_id: started.run_id,
            parent_thread_id: reopened.parent_thread_id,
            parent_turn_id: reopened.parent_turn_id,
            role: reopened.role,
        };
        self.watch(resumed.clone(), started.run_id, started.turn_id, None);
        Ok(resumed)
    }

    /// `update`：改目标 / 约束（issue #190 第 2 条）。
    ///
    /// - **在跑** → 写一条 `InboxKind::Steer` 到子线程收件箱，绑它当前的 run：
    ///   引擎在下一个步骤边界用 `claim_steering` 取走，效果是"这一回合改主意"，
    ///   而不是"另起一个回合"；
    /// - **已结束** → 落进断点的 `goal` / `constraints`，下一次 `resume` 带着新
    ///   契约起跑。
    async fn update(
        &self,
        handle: &SubAgentHandle,
        directive: SubAgentDirective,
    ) -> Result<(), SubAgentError> {
        if directive.is_empty() {
            return Err(SubAgentError::Transport(
                "update 至少要给一个 goal 或 constraint".to_owned(),
            ));
        }
        let record = self.record_for(handle).await?;
        if record.status.is_terminal() {
            // 已结束：只改断点，不起回合（要不要接着跑由调用方用 resume 决定）。
            let goal = directive.goal.as_deref();
            let constraints = directive.constraints;
            self.state
                .stores
                .subagent
                .save_checkpoint(
                    &record.name,
                    CheckpointWrite {
                        turn_id: None,
                        item_seq: None,
                        artifacts: None,
                        report: None,
                        goal,
                        // 省略 constraints = 不改：不能顺手清空已有约束。
                        constraints: (!constraints.is_empty()).then_some(constraints.as_slice()),
                    },
                )
                .await
                .map_err(|err| SubAgentError::Transport(err.to_string()))?;
            return Ok(());
        }

        self.state
            .stores
            .inbox
            .append(NewInboxItem {
                id: ItemId::now(),
                thread_id: record.thread_id,
                user_id: &record.user_id,
                run_id: Some(record.run_id),
                kind: InboxKind::Steer,
                content: &format!("【任务契约更新】\n{}", directive.render()),
                attachments: &[],
                // 幂等键留空：同一次 update 的重复投递不该被合并，模型需要看到
                // 每一次契约变更（与 HTTP 面按 input_id 去重的语义不同）。
                idempotency_key: None,
            })
            .await
            .map_err(|err| SubAgentError::Transport(format!("投递 update 失败: {err}")))?;
        // 断点也留一份：即使这一回合立刻结束，下一次 resume 仍看得到新契约。
        let goal = directive.goal.as_deref();
        let constraints = directive.constraints;
        if goal.is_some() || !constraints.is_empty() {
            self.state
                .stores
                .subagent
                .save_checkpoint(
                    &record.name,
                    CheckpointWrite {
                        turn_id: None,
                        item_seq: None,
                        artifacts: None,
                        report: None,
                        goal,
                        constraints: (!constraints.is_empty()).then_some(constraints.as_slice()),
                    },
                )
                .await
                .map_err(|err| SubAgentError::Transport(err.to_string()))?;
        }
        Ok(())
    }

    async fn report(
        &self,
        handle: &SubAgentHandle,
    ) -> Result<Option<roostbot_core::SubAgentReport>, SubAgentError> {
        let record = self.record_for(handle).await?;
        Ok(self
            .state
            .stores
            .subagent
            .checkpoint(&record.name)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))?
            .and_then(|checkpoint| checkpoint.report))
    }

    async fn checkpoint(
        &self,
        handle: &SubAgentHandle,
    ) -> Result<Option<SubAgentCheckpoint>, SubAgentError> {
        let record = self.record_for(handle).await?;
        self.state
            .stores
            .subagent
            .checkpoint(&record.name)
            .await
            .map_err(|err| SubAgentError::Transport(err.to_string()))
    }
}

/// 内存模式（没有数据库）的占位 spawner。
///
/// 与真实实现的区别只有一点：**不跨线程**。工具面形状不变（模型照样能调
/// `spawn_agent`），但它立即返回一个"已完成"的结论，不会在后台起子回合——
/// 内存存储随进程消亡，"后台"没有可恢复的语义。
#[derive(Debug, Default)]
pub struct FakeSubAgentSpawner;

#[async_trait]
impl SubAgentSpawner for FakeSubAgentSpawner {
    async fn spawn(
        &self,
        parent: ParentScope,
        spec: SubAgentSpec,
    ) -> Result<SubAgentHandle, SubAgentError> {
        Ok(SubAgentHandle {
            id: SubAgentHub::next_id(),
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            parent_thread_id: parent.thread_id,
            parent_turn_id: parent.turn_id,
            role: spec.role,
        })
    }

    async fn send(&self, _handle: &SubAgentHandle, _message: String) -> Result<(), SubAgentError> {
        Ok(())
    }

    async fn wait(
        &self,
        _handle: &SubAgentHandle,
        _timeout: Option<Duration>,
    ) -> Result<WaitOutcome, SubAgentError> {
        Ok(WaitOutcome::Completed {
            summary: "（内存模式：子代理不会真的运行）".to_owned(),
        })
    }

    async fn close(&self, _handle: &SubAgentHandle) -> Result<(), SubAgentError> {
        Ok(())
    }

    async fn result(&self, _handle: &SubAgentHandle) -> Result<WaitOutcome, SubAgentError> {
        Ok(WaitOutcome::Completed {
            summary: "（内存模式：子代理不会真的运行）".to_owned(),
        })
    }

    async fn list(
        &self,
        _parent_thread_id: ThreadId,
    ) -> Result<Vec<SubAgentHandle>, SubAgentError> {
        Ok(Vec::new())
    }
}

/// 子代理是否使用私有工作目录。默认 false：产物落在共享工作区，父会话与
/// 子会话看到同一棵树；显式环境变量用于需要隔离的部署 / 测试。
fn subagent_isolation_enabled() -> bool {
    std::env::var("ROOSTBOT_SUBAGENT_ISOLATED")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use roostbot_agent::message::ToolCall;
    use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, ScriptedModel};
    use roostbot_agent::subagent::{ParentScope, SubAgentSpawner, SubAgentSpec};
    use roostbot_core::{BotId, Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
    use roostbot_protocol::item::{ItemKind, ThreadSettings};
    use roostbot_protocol::{Thread, TurnStatus};
    use roostbot_store::{ApprovalMode, BotStatus, NewBot, ROLE_ANALYST, SubAgentStatus};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog, ModelFactory, ResolvedModel};
    use crate::demo_model::EchoModel;

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
        {"key":"alt","display_name":"Alt","provider":"local","model_id":"alt",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    /// 慢模型 + 一个工具调用：保证回合在取消时能停在检查点上（纯文本完成
    /// 不经过取消检查，这是引擎当前的行为）。
    #[derive(Debug)]
    struct SlowToolModel {
        delay: Duration,
    }

    #[async_trait]
    impl Model for SlowToolModel {
        async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            tokio::time::sleep(self.delay).await;
            Ok(ModelResponse {
                text: Some("做完了".to_owned()),
                tool_calls: vec![ToolCall {
                    id: "call-1".to_owned(),
                    name: "update_plan".to_owned(),
                    args: json!({ "plan": [] }),
                }],
                ..ModelResponse::default()
            })
        }
    }

    /// 记录"这次构造的是哪个模型 key"与"广告了哪些工具"的工厂。
    #[derive(Debug)]
    struct RecordingFactory {
        seen_keys: Arc<std::sync::Mutex<Vec<String>>>,
        seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    }

    impl ModelFactory for RecordingFactory {
        fn build(&self, resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
            self.seen_keys
                .lock()
                .expect("记录锁未被毒化")
                .push(resolved.key.clone());
            Ok(Arc::new(RecordingToolsModel {
                seen_tools: self.seen_tools.clone(),
            }))
        }
    }

    #[derive(Debug)]
    struct RecordingToolsModel {
        seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl Model for RecordingToolsModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.seen_tools
                .lock()
                .expect("记录锁未被毒化")
                .push(request.tools.iter().map(|tool| tool.name.clone()).collect());
            Ok(ModelResponse {
                text: Some("好的".to_owned()),
                ..ModelResponse::default()
            })
        }
    }

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: std::env::temp_dir().join(format!("roostbot-sa-{}", Uuid::now_v7())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state(model: Arc<dyn Model>) -> AppState {
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build()
    }

    fn spawner(state: &AppState, limits: SubAgentLimits) -> RealSubAgentSpawner {
        RealSubAgentSpawner::new(state.clone(), limits)
    }

    async fn seed_parent(state: &AppState, user: &str) -> ParentScope {
        let thread = Thread {
            id: ThreadId::now(),
            workspace_id: WorkspaceId::now(),
            title: Some("父线程".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };
        state
            .stores
            .thread
            .create(thread.clone(), user)
            .await
            .unwrap();
        // 父回合在跑：完成通知需要一个真实的 run_id（items.run_id 有外键）。
        state
            .stores
            .thread
            .begin_run(thread.id, RunId::now())
            .await
            .unwrap();
        ParentScope {
            thread_id: thread.id,
            turn_id: TurnId::now(),
        }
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

    /// 父线程 + **已打开的父 run 帧通道**：issue #306 的转发目标（`seed_parent`
    /// 只占住 run，不建通道，适合不关心 SSE 的测试）。
    async fn seed_parent_with_open_run(state: &AppState, user: &str) -> (ParentScope, RunId) {
        let thread = Thread {
            id: ThreadId::now(),
            workspace_id: WorkspaceId::now(),
            title: Some("父线程".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };
        state
            .stores
            .thread
            .create(thread.clone(), user)
            .await
            .unwrap();
        let run_id = RunId::now();
        state
            .stores
            .thread
            .begin_run(thread.id, run_id)
            .await
            .unwrap();
        state.runs.open(thread.id, run_id);
        (
            ParentScope {
                thread_id: thread.id,
                turn_id: TurnId::now(),
            },
            run_id,
        )
    }

    /// 父 run 的帧回放（测试用；订阅本身不改状态）。
    fn replay_of(state: &AppState, run_id: RunId) -> Vec<roostbot_protocol::Frame> {
        state
            .runs
            .subscribe(run_id, None)
            .map_or_else(Vec::new, |subscription| subscription.replay)
    }

    /// 父 run 回放里的 `subagent_done` 条数。
    fn done_frame_count(frames: &[roostbot_protocol::Frame]) -> usize {
        frames
            .iter()
            .filter(|frame| matches!(frame.notification, Notification::SubAgentDone { .. }))
            .count()
    }

    #[tokio::test]
    async fn spawn_creates_child_thread_linked_to_parent() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());

        let handle = spawner
            .spawn(parent, SubAgentSpec::new("查估值").with_role("research"))
            .await
            .expect("spawn 应成功");

        let stored = state.stores.thread.load(handle.thread_id).await.unwrap();
        let child = stored.thread.expect("子线程应存在");
        assert_eq!(child.parent_thread_id, Some(parent.thread_id));
        // issue #309：子代理继承父线程的工作区（sandbox / MCP sidecar 都挂在它上面）。
        let parent_workspace = state
            .stores
            .thread
            .load(parent.thread_id)
            .await
            .unwrap()
            .thread
            .expect("父线程应存在")
            .workspace_id;
        assert_eq!(child.workspace_id, parent_workspace);
        assert_eq!(
            state
                .stores
                .thread
                .owner(handle.thread_id)
                .await
                .unwrap()
                .as_deref(),
            Some("user-a")
        );
        assert_eq!(handle.parent_thread_id, parent.thread_id);
        assert!(handle.id.starts_with("sa-"));

        let record = state
            .stores
            .subagent
            .get(&handle.id)
            .await
            .unwrap()
            .expect("登记行应存在");
        assert_eq!(record.depth, 1);
        assert_eq!(record.thread_id, handle.thread_id);

        let outcome = spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert!(matches!(outcome, WaitOutcome::Completed { .. }));

        let listed = spawner.list(parent.thread_id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, handle.id);
    }

    #[tokio::test]
    async fn completion_notification_is_written_to_the_parent_thread() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("找调用点"))
            .await
            .unwrap();

        let item = poll_until(|| {
            let state = &state;
            async move {
                let stored = state.stores.thread.load(parent.thread_id).await.ok()?;
                stored
                    .items
                    .into_iter()
                    .find(|item| matches!(item.kind, ItemKind::SubAgentResult { .. }))
            }
        })
        .await;

        assert_eq!(item.turn_id, parent.turn_id);
        match item.kind {
            ItemKind::SubAgentResult {
                child_thread_id,
                status,
                summary,
            } => {
                assert_eq!(child_thread_id, handle.thread_id);
                assert_eq!(status, "completed");
                assert!(
                    summary.contains("收到：找调用点"),
                    "摘要应是子代理最后一条 agent_message，实际: {summary}"
                );
            }
            other => panic!("通知类型不对: {other:?}"),
        }
    }

    /// issue #306：spawn 之后，父 run 的帧总线上依次出现
    /// `subagent_started` → `subagent_status{running}` → 子工具 / 正文帧 →
    /// 终态 `subagent_status` + `subagent_done`。
    #[tokio::test]
    async fn spawn_forwards_the_child_frames_to_the_parent_run() {
        let state = state(Arc::new(ScriptedModel::new(vec![
            ModelResponse {
                text: Some("先看一眼".to_owned()),
                tool_calls: vec![ToolCall {
                    id: "call-1".to_owned(),
                    name: "update_plan".to_owned(),
                    args: json!({ "plan": [] }),
                }],
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("找到了三处调用点".to_owned()),
                ..ModelResponse::default()
            },
        ])));
        let (parent, parent_run) = seed_parent_with_open_run(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(
                parent,
                SubAgentSpec::new("找调用点")
                    .with_role("research")
                    .with_tool_call_id("call-spawn"),
            )
            .await
            .unwrap();

        let frames = poll_until(|| {
            let state = &state;
            async move {
                let replay = replay_of(state, parent_run);
                replay
                    .iter()
                    .any(|frame| matches!(frame.notification, Notification::SubAgentDone { .. }))
                    .then_some(replay)
            }
        })
        .await;

        let types: Vec<&str> = frames
            .iter()
            .map(|frame| frame.notification.type_name())
            .collect();
        assert_eq!(
            types.first().copied(),
            Some("subagent_started"),
            "started 必须先于任何转发帧: {types:?}"
        );
        assert_eq!(
            types.get(1).copied(),
            Some("subagent_status"),
            "running 紧跟 started: {types:?}"
        );
        // 子代理帧的**最后一条**是 done。父线程的 `sub_agent_result` item
        // （`notify_parent` 在 done 之后落库并 emit）可能紧随其后出现在回放里，
        // 所以按子代理帧过滤，别把那条父 item 当成收口帧。
        let last_subagent = types
            .iter()
            .rev()
            .find(|kind| kind.starts_with("subagent_"));
        assert_eq!(
            last_subagent.copied(),
            Some("subagent_done"),
            "done 必须收口: {types:?}"
        );
        for expected in [
            "subagent_tool_call",
            "subagent_tool_result",
            "subagent_message",
        ] {
            assert!(types.contains(&expected), "缺少 {expected}: {types:?}");
        }
        // 每条转发帧都定位在父 run / 父线程上（Frame 的传输字段）。
        for frame in &frames {
            assert_eq!(frame.run_id, parent_run);
            assert_eq!(frame.thread_id, parent.thread_id);
        }

        // started 的展示字段：agent 名 / 父子定位 / 角色 / 标题 / 工具调用 id。
        let started = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::SubAgentStarted {
                    agent,
                    parent_run_id,
                    child_thread_id,
                    child_run_id,
                    role,
                    title,
                    tool_call_id,
                } => Some((
                    agent.clone(),
                    *parent_run_id,
                    *child_thread_id,
                    *child_run_id,
                    role.clone(),
                    title.clone(),
                    tool_call_id.clone(),
                )),
                _ => None,
            })
            .expect("有 subagent_started");
        assert_eq!(started.0, format!("task:{}", handle.id));
        assert_eq!(started.1, parent_run);
        assert_eq!(started.2, handle.thread_id);
        assert_eq!(started.3, handle.run_id);
        assert_eq!(started.4, "research");
        assert_eq!(started.5, "找调用点");
        assert_eq!(started.6, "call-spawn");

        // 子消息的 phase 三态齐全（start / delta / complete）。
        let phases: Vec<&str> = frames
            .iter()
            .filter_map(|frame| match &frame.notification {
                Notification::SubAgentMessage { phase, .. } => Some(phase.as_str()),
                _ => None,
            })
            .collect();
        for phase in ["start", "delta", "complete"] {
            assert!(phases.contains(&phase), "缺少 phase={phase}: {phases:?}");
        }
        // 子帧都带同一个 agent 名与父 run。
        for frame in &frames {
            match &frame.notification {
                Notification::SubAgentToolCall {
                    agent,
                    parent_run_id,
                    ..
                }
                | Notification::SubAgentToolResult {
                    agent,
                    parent_run_id,
                    ..
                }
                | Notification::SubAgentMessage {
                    agent,
                    parent_run_id,
                    ..
                }
                | Notification::SubAgentStatus {
                    agent,
                    parent_run_id,
                    ..
                }
                | Notification::SubAgentDone {
                    agent,
                    parent_run_id,
                    ..
                } => {
                    assert_eq!(agent, &format!("task:{}", handle.id));
                    assert_eq!(*parent_run_id, parent_run);
                }
                _ => {}
            }
        }

        // done 带登记表状态 + 结案文本 + 子回合用量。
        let done = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::SubAgentDone {
                    status,
                    summary,
                    usage,
                    ..
                } => Some((status.clone(), summary.clone(), usage.clone())),
                _ => None,
            })
            .expect("有 subagent_done");
        assert_eq!(done.0, "completed");
        assert!(
            done.1.contains("找到了三处调用点"),
            "摘要来自子代理最后一条 agent_message: {done:?}"
        );
        assert!(done.2.is_some(), "done 应带子回合 turn_completed 的 usage");

        // 终态 status 用回合词表。
        let terminal_status = frames
            .iter()
            .rev()
            .find_map(|frame| match &frame.notification {
                Notification::SubAgentStatus { status, .. } if status != "running" => {
                    Some(status.clone())
                }
                _ => None,
            });
        assert_eq!(terminal_status.as_deref(), Some("completed"));
    }

    /// issue #306：`send` 起的新回合不重发 started，但会再发一轮 running →
    /// 子帧 → status/done（同一张卡片接着更新）。
    #[tokio::test]
    async fn send_forwards_the_new_turn_to_the_parent_run() {
        let state = state(Arc::new(ScriptedModel::new(vec![
            ModelResponse {
                text: Some("第一问的回答".to_owned()),
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("第二问的回答".to_owned()),
                ..ModelResponse::default()
            },
        ])));
        let (parent, parent_run) = seed_parent_with_open_run(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("第一问"))
            .await
            .unwrap();

        poll_until(|| {
            let state = &state;
            async move { (done_frame_count(&replay_of(state, parent_run)) >= 1).then_some(()) }
        })
        .await;
        // PR #308 review（issue #306）：终态帧先于 `finish()` 发，所以"看到 done"时登记可能
        // 仍是 running；`send` 要求登记已终态，先等它落库。
        poll_until(|| {
            let state = &state;
            let name = handle.id.clone();
            async move {
                let record = state.stores.subagent.get(&name).await.ok()??;
                record.status.is_terminal().then_some(())
            }
        })
        .await;

        spawner.send(&handle, "第二问".to_owned()).await.unwrap();
        let frames = poll_until(|| {
            let state = &state;
            async move {
                let replay = replay_of(state, parent_run);
                (done_frame_count(&replay) >= 2).then_some(replay)
            }
        })
        .await;
        let started = frames
            .iter()
            .filter(|frame| matches!(frame.notification, Notification::SubAgentStarted { .. }))
            .count();
        assert_eq!(started, 1, "send 的新回合不重发 subagent_started");
        assert_eq!(
            done_frame_count(&frames),
            2,
            "两个回合各有一条 subagent_done"
        );

        // 第二个回合的 running 帧出现在第一条 done 之后。
        let first_done = frames
            .iter()
            .position(|frame| matches!(frame.notification, Notification::SubAgentDone { .. }))
            .expect("有第一条 done");
        let second_running = frames.iter().skip(first_done).any(|frame| {
            matches!(
                &frame.notification,
                Notification::SubAgentStatus { status, .. } if status == "running"
            )
        });
        assert!(second_running, "send 的回合应重新发 running: {frames:?}");
    }

    #[tokio::test]
    async fn wait_times_out_instead_of_hanging() {
        let state = state(Arc::new(SlowToolModel {
            delay: Duration::from_secs(2),
        }));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("慢慢来"))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let outcome = spawner
            .wait(&handle, Some(Duration::from_millis(20)))
            .await
            .unwrap();
        assert_eq!(outcome, WaitOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));

        // 取消后能正常收口（不是永久 Running）。
        spawner.close(&handle).await.unwrap();
        let outcome = spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert!(matches!(outcome, WaitOutcome::Failed { .. }));
    }

    #[tokio::test]
    async fn fourth_concurrent_spawn_is_rejected_with_limit() {
        let state = state(Arc::new(SlowToolModel {
            delay: Duration::from_secs(5),
        }));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());

        for index in 0..3 {
            spawner
                .spawn(parent, SubAgentSpec::new(format!("任务 {index}")))
                .await
                .expect("前三个应成功");
        }
        let err = spawner
            .spawn(parent, SubAgentSpec::new("任务 4"))
            .await
            .unwrap_err();
        match err {
            SubAgentError::Limit { limit } => assert_eq!(limit, 3),
            other => panic!("期望 Limit，实际: {other}"),
        }
    }

    #[tokio::test]
    async fn spawn_from_a_second_level_agent_hits_the_depth_limit() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());

        let first = spawner
            .spawn(parent, SubAgentSpec::new("第一层"))
            .await
            .unwrap();
        // 第一层子代理再派生 → 深度 2（允许）。
        let second = spawner
            .spawn(
                ParentScope {
                    thread_id: first.thread_id,
                    turn_id: TurnId::now(),
                },
                SubAgentSpec::new("第二层"),
            )
            .await
            .expect("深度 2 应允许");
        // 第二层再派生 → 深度 3（超过默认 2）。
        let err = spawner
            .spawn(
                ParentScope {
                    thread_id: second.thread_id,
                    turn_id: TurnId::now(),
                },
                SubAgentSpec::new("第三层"),
            )
            .await
            .unwrap_err();
        match err {
            SubAgentError::Depth { max_depth } => assert_eq!(max_depth, 2),
            other => panic!("期望 Depth，实际: {other}"),
        }
    }

    #[tokio::test]
    async fn close_cancels_the_child_turn() {
        let state = state(Arc::new(SlowToolModel {
            delay: Duration::from_secs(2),
        }));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("会被取消"))
            .await
            .unwrap();
        let record = state
            .stores
            .subagent
            .get(&handle.id)
            .await
            .unwrap()
            .unwrap();

        spawner.close(&handle).await.unwrap();
        let outcome = spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert!(matches!(outcome, WaitOutcome::Failed { .. }));
        let run = state
            .stores
            .thread
            .run_for_turn(handle.thread_id, record.turn_id)
            .await
            .unwrap()
            .expect("回合应已落库");
        assert_eq!(run.status, TurnStatus::Cancelled);
    }

    /// issue #190 第 1/3 条：收口时写断点 + 兜底报告；`resume` 从断点续跑。
    #[tokio::test]
    async fn resume_continues_from_the_checkpoint() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("第一问"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        poll_until(|| {
            let state = &state;
            let name = handle.id.clone();
            async move {
                let checkpoint = state.stores.subagent.checkpoint(&name).await.ok()??;
                checkpoint.turn_id.is_some().then_some(())
            }
        })
        .await;

        // 收口时写下的断点：水位在 + 有一份兜底报告（子代理没主动 report_to）。
        let checkpoint = spawner
            .checkpoint(&handle)
            .await
            .unwrap()
            .expect("终态之后应当有断点");
        assert!(checkpoint.turn_id.is_some(), "水位必须记下来");
        let report = spawner
            .report(&handle)
            .await
            .unwrap()
            .expect("兜底报告应当存在");
        assert!(!report.summary.is_empty(), "兜底报告要带上次结论");

        // resume 起的是**新的**回合，开场白由断点生成。
        let resumed = spawner.resume(&handle).await.unwrap();
        assert_ne!(resumed.run_id, handle.run_id, "续跑必须是一个新回合");
        let outcome = spawner
            .wait(&resumed, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        match outcome {
            WaitOutcome::Completed { summary } => {
                assert!(
                    summary.contains("收到：【续跑】"),
                    "开场白应带续跑标记: {summary}"
                );
            }
            other => panic!("期望 Completed，实际: {other:?}"),
        }
    }

    /// issue #190 第 2 条：`update` 打在**已结束**的子代理上只改断点，不起回合。
    #[tokio::test]
    async fn update_on_a_finished_agent_lands_in_the_checkpoint() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("第一问"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        poll_until(|| {
            let state = &state;
            let name = handle.id.clone();
            async move {
                let record = state.stores.subagent.get(&name).await.ok()??;
                record.status.is_terminal().then_some(())
            }
        })
        .await;

        spawner
            .update(
                &handle,
                roostbot_agent::subagent::SubAgentDirective {
                    goal: Some("补一个 DCF".to_owned()),
                    constraints: vec!["只用公开数据".to_owned()],
                },
            )
            .await
            .unwrap();

        let checkpoint = spawner.checkpoint(&handle).await.unwrap().unwrap();
        assert_eq!(checkpoint.goal.as_deref(), Some("补一个 DCF"));
        assert_eq!(checkpoint.constraints, ["只用公开数据"]);
        // 关键：报告与水位没被这次写入抹掉（列级 patch 的意义）。
        assert!(checkpoint.turn_id.is_some());
        assert!(spawner.report(&handle).await.unwrap().is_some());
        // 也没起新回合：回合数应该还是 1。
        let stored = state.stores.thread.load(handle.thread_id).await.unwrap();
        let turns: std::collections::BTreeSet<_> =
            stored.items.iter().map(|item| item.turn_id).collect();
        assert_eq!(turns.len(), 1, "update 不该起新回合");
    }

    #[tokio::test]
    async fn send_appends_a_new_turn_to_a_finished_agent() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("第一问"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        // 等后台 watcher 把登记行写成终态（wait 与 watcher 是并行的）。
        poll_until(|| {
            let state = &state;
            let name = handle.id.clone();
            async move {
                let record = state.stores.subagent.get(&name).await.ok()??;
                record.status.is_terminal().then_some(())
            }
        })
        .await;

        spawner.send(&handle, "第二问".to_owned()).await.unwrap();
        let outcome = spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        match outcome {
            WaitOutcome::Completed { summary } => assert!(summary.contains("收到：第二问")),
            other => panic!("期望 Completed，实际: {other:?}"),
        }
    }

    #[tokio::test]
    async fn child_inherits_the_parent_bot_identity() {
        let seen_keys: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        let state = AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(RecordingFactory {
                seen_keys: seen_keys.clone(),
                seen_tools: seen_tools.clone(),
            }))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build();
        let user = "user-a";
        let bot = state
            .stores
            .bots
            .create_bot(NewBot {
                id: Uuid::now_v7(),
                user_id: user.to_owned(),
                workspace_id: None,
                name: "分析员".to_owned(),
                role: ROLE_ANALYST.to_owned(),
                runtime: "local".to_owned(),
                persona: String::new(),
                avatar: json!({}),
                provider: None,
                // 与目录默认（echo）不同：模型只能来自 bot 身份。
                model: Some("alt".to_owned()),
                skills: Vec::new(),
                tools_allow: vec!["spawn_agent".to_owned()],
                tools_deny: Vec::new(),
                approval: ApprovalMode::Auto,
                memory_scopes: Vec::new(),
                status: BotStatus::Active,
                primary_thread_id: None,
                created_by: user.to_owned(),
            })
            .await
            .unwrap();
        let thread = Thread {
            id: ThreadId::now(),
            workspace_id: WorkspaceId::now(),
            title: Some("父线程".to_owned()),
            parent_thread_id: None,
            bot_id: Some(BotId::from_uuid(bot.id)),
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };
        state
            .stores
            .thread
            .create(thread.clone(), user)
            .await
            .unwrap();
        state
            .stores
            .thread
            .begin_run(thread.id, RunId::now())
            .await
            .unwrap();

        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(
                ParentScope {
                    thread_id: thread.id,
                    turn_id: TurnId::now(),
                },
                SubAgentSpec::new("继承身份"),
            )
            .await
            .unwrap();
        let child = state
            .stores
            .thread
            .load(handle.thread_id)
            .await
            .unwrap()
            .thread
            .expect("子线程应存在");
        assert_eq!(child.bot_id, Some(BotId::from_uuid(bot.id)));
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(seen_keys.lock().unwrap().as_slice(), ["alt"]);
        let tools = seen_tools.lock().unwrap();
        let tools = tools.first().expect("子代理回合应调用过模型");
        assert_eq!(
            tools.as_slice(),
            ["spawn_agent"],
            "工具面应被 bot 的 tools_allow 窄化"
        );
    }

    /// issue #309 P0：角色预设的 `tools` / `deny_tools` 必须真正收窄子代理的
    /// 工具面，后台子代理还必须看不到 `ask_user`。
    #[tokio::test]
    async fn research_role_narrows_the_background_tool_surface() {
        let seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        let state = AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(RecordingFactory {
                seen_keys: Arc::default(),
                seen_tools: seen_tools.clone(),
            }))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build();
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("查行情").with_role("research"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();

        let seen = seen_tools.lock().unwrap();
        let tools = seen.first().expect("子代理回合应调用过模型");
        assert!(
            tools.iter().any(|tool| tool == "report_to"),
            "research 的只读工具应保留: {tools:?}"
        );
        for denied in [
            "run_command",
            "write_file",
            "edit_file",
            "ask_user",
            "spawn_agent",
        ] {
            assert!(
                !tools.iter().any(|tool| tool == denied),
                "research 角色不能看到 {denied}: {tools:?}"
            );
        }
    }

    /// 默认角色（`tools` 为空）不额外收窄，但 `ask_user` 仍必须被后台移除。
    #[tokio::test]
    async fn background_agents_never_see_ask_user() {
        let seen_tools: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::default();
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录合法"));
        let state = AppState::builder(settings(), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(RecordingFactory {
                seen_keys: Arc::default(),
                seen_tools: seen_tools.clone(),
            }))
            .with_artifact_blobs(Arc::new(crate::artifacts::FakeBlobs::new()))
            .build();
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("随便做点事"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();

        let seen = seen_tools.lock().unwrap();
        let tools = seen.first().expect("子代理回合应调用过模型");
        assert!(
            !tools.iter().any(|tool| tool == "ask_user"),
            "后台子代理没有人能回答问题卡: {tools:?}"
        );
    }

    #[tokio::test]
    async fn result_for_an_unknown_handle_is_an_error() {
        let state = state(Arc::new(EchoModel));
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = SubAgentHandle {
            id: "sa-missing".to_owned(),
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            parent_thread_id: ThreadId::now(),
            parent_turn_id: TurnId::now(),
            role: None,
        };
        assert!(matches!(
            spawner.result(&handle).await.unwrap_err(),
            SubAgentError::Unknown(_)
        ));
    }

    #[test]
    fn limits_parse_from_config_with_defaults() {
        assert_eq!(
            SubAgentLimits::parse(Some("5"), Some("4")),
            SubAgentLimits {
                max_concurrency: 5,
                max_depth: 4
            }
        );
        assert_eq!(
            SubAgentLimits::parse(Some("0"), Some("not-a-number")),
            SubAgentLimits::default()
        );
        assert_eq!(
            SubAgentLimits::parse(None, None),
            SubAgentLimits {
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                max_depth: DEFAULT_MAX_DEPTH
            }
        );
    }

    #[tokio::test]
    async fn finished_agent_keeps_its_summary_for_result() {
        let state = state(Arc::new(EchoModel));
        let parent = seed_parent(&state, "user-a").await;
        let spawner = spawner(&state, SubAgentLimits::default());
        let handle = spawner
            .spawn(parent, SubAgentSpec::new("留个结论"))
            .await
            .unwrap();
        spawner
            .wait(&handle, Some(Duration::from_secs(5)))
            .await
            .unwrap();

        let summary = poll_until(|| {
            let state = &state;
            let name = handle.id.clone();
            async move {
                let record = state.stores.subagent.get(&name).await.ok()??;
                if record.status == SubAgentStatus::Completed {
                    record.summary
                } else {
                    None
                }
            }
        })
        .await;
        assert!(summary.contains("收到：留个结论"));
        assert!(matches!(
            spawner.result(&handle).await.unwrap(),
            WaitOutcome::Completed { .. }
        ));
    }
}

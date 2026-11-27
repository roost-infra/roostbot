//! 交棒命令的**落库实现**与 **watcher**（worker 的 `command_job_watch` 调用）。
//!
//! 分工：
//! - `run_command` 交棒时写一行 `command_jobs`（`status=running`）并返回 `job_id`；
//! - 进程内的等待器（持有 `ExecServer` 未来的那个任务）负责写终态；
//! - **watcher 只做回写**：把已结束的行 upsert 成一个 `command_output` item；
//!   对"仍然在跑、且已经超过 wait + grace"的行，也写一条 `still_running` 的提醒。
//!
//! 为什么不在这里"查 provider 状态判断结束"：`SandboxProvider` 只描述机器生死，
//! 没有"某条命令跑到哪了"。猜终态（比如机器还在 = 命令还在跑）会在容器复用后
//! 把上一条命令的输出安到下一条上。真相是持有未来的那个任务，watcher 不抢它。
//!
//! 进程重启会丢掉等待器：这样的行会一直 `running`，watcher 只在第一次提醒
//! "仍在运行"。这是**接受的取舍**（宁可显示"仍在跑"，也不要伪造一个终态），
//! 记录在 `docs/design/sandbox-providers.md` §8。

use std::time::Duration;

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_db::{CommandJobRepo, CommandJobRow, NewCommandJobRow};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_store::{ThreadEvent, ThreadStore};
use roostbot_tools::{CommandJob, CommandJobId, CommandJobStore, CommandOutcome, CommandStatus};
use sqlx::PgPool;

/// 一次 watcher 最多处理多少行（一条一条 append item，别让单个 job 跑太久）。
pub const WATCH_LIMIT: usize = 50;
/// "还在跑"的提醒延迟：超过 `wait + grace` 才提醒，避免把正常的交棒也刷成两条。
pub const STALE_GRACE: Duration = Duration::from_secs(120);

/// 一次扫描的结果（日志与测试断言用）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WatchSummary {
    /// 已结束并回写了终态 item 的行数。
    pub finished: usize,
    /// 仍在大跑、回写了 `still_running` 提醒的行数。
    pub still_running: usize,
    /// 没有 turn 归属、跳过回写的行数（直接调用没有回合上下文）。
    pub skipped: usize,
}

/// 扫描一轮：认领 → upsert item。
///
/// 返回 `Err` 只用于**存储故障**（让 worker 的 `JobRepo::fail` 退避重试）；
/// 单条 item 写失败只记日志，不阻塞其它行。
pub async fn watch_once(
    jobs: &dyn CommandJobStore,
    threads: &dyn ThreadStore,
) -> Result<WatchSummary, String> {
    watch_once_with_grace(jobs, threads, STALE_GRACE).await
}

/// 同 [`watch_once`]，但显式指定"多久没结束才算跑得久"（测试与调参用）。
pub async fn watch_once_with_grace(
    jobs: &dyn CommandJobStore,
    threads: &dyn ThreadStore,
    grace: Duration,
) -> Result<WatchSummary, String> {
    let mut summary = WatchSummary::default();

    let finished = jobs
        .claim_finished(WATCH_LIMIT)
        .await
        .map_err(|err| format!("扫已结束命令失败: {err}"))?;
    for job in finished {
        match write_item(threads, &job, false).await {
            Ok(true) => summary.finished += 1,
            Ok(false) => summary.skipped += 1,
            Err(err) => tracing::warn!(job = %job.id, error = %err, "回写命令输出失败"),
        }
    }

    let running = jobs
        .claim_still_running(grace, WATCH_LIMIT)
        .await
        .map_err(|err| format!("扫仍在运行的命令失败: {err}"))?;
    for job in running {
        match write_item(threads, &job, true).await {
            Ok(true) => summary.still_running += 1,
            Ok(false) => summary.skipped += 1,
            Err(err) => tracing::warn!(job = %job.id, error = %err, "回写命令状态失败"),
        }
    }

    Ok(summary)
}

/// 把一行命令写成一个 `command_output` item。
///
/// item id **由 job id 派生**：同一条命令从"仍在运行"到"结束"是同一个 item 的
/// upsert，前端按 id 更新那一行，而不是多出一条。
async fn write_item(
    threads: &dyn ThreadStore,
    job: &CommandJob,
    still_running: bool,
) -> Result<bool, roostbot_store::StoreError> {
    let Some(turn_id) = job.turn_id else {
        // 没有回合上下文 = 没有 turn 可挂；账本里仍有这一行。
        return Ok(false);
    };
    let status = if still_running {
        ItemStatus::Started
    } else {
        match job.status {
            CommandStatus::Done => ItemStatus::Completed,
            CommandStatus::Running | CommandStatus::Failed | CommandStatus::Killed => {
                ItemStatus::Failed
            }
        }
    };
    let item = Item {
        seq: None,
        id: ItemId::from_uuid(job.id),
        turn_id,
        status,
        kind: ItemKind::CommandOutput {
            job_id: job.id.to_string(),
            status: job.status.as_str().to_owned(),
            exit_code: job.exit_code,
            stdout_tail: job.stdout_tail.clone(),
            still_running,
        },
    };
    threads
        .append(
            job.thread_id,
            ThreadEvent::ItemUpserted {
                run_id: job.run_id,
                item,
            },
        )
        .await?;
    Ok(true)
}

// ---------------------------------------------------------------- Postgres

/// `command_jobs` 的 Postgres 实现（`roostbot-tools` 的 trait，仓储在 `roostbot-db`）。
#[derive(Debug, Clone)]
pub struct PgCommandJobStore {
    pool: PgPool,
}

impl PgCommandJobStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// 行 → 领域对象。`wait_secs` 是 `integer`，负值按 0 处理（不该出现）。
fn row_to_job(row: CommandJobRow) -> CommandJob {
    CommandJob {
        id: row.id,
        thread_id: ThreadId::from_uuid(row.thread_id),
        run_id: RunId::from_uuid(row.run_id),
        turn_id: row.turn_id.map(TurnId::from_uuid),
        command: row.command,
        status: CommandStatus::from_db(&row.status),
        exit_code: row.exit_code,
        stdout_tail: row.stdout_tail,
        stderr_tail: row.stderr_tail,
        wait_secs: u64::try_from(row.wait_secs).unwrap_or(0),
        started_at: row.started_at,
        ended_at: row.ended_at,
    }
}

fn store_error(err: &sqlx::Error) -> roostbot_agent::tool::ToolError {
    roostbot_agent::tool::ToolError::Failed(format!("command_jobs 存储失败: {err}"))
}

#[async_trait]
impl CommandJobStore for PgCommandJobStore {
    async fn start(
        &self,
        job: roostbot_tools::NewCommandJob,
    ) -> Result<(), roostbot_agent::tool::ToolError> {
        CommandJobRepo::start(
            &self.pool,
            &NewCommandJobRow {
                id: job.id,
                thread_id: job.thread_id.as_uuid(),
                run_id: job.run_id.as_uuid(),
                turn_id: job.turn_id.map(|turn| turn.as_uuid()),
                command: job.command,
                wait_secs: i32::try_from(job.wait_secs).unwrap_or(i32::MAX),
            },
        )
        .await
        .map_err(|err| store_error(&err))
    }

    async fn finish(
        &self,
        id: CommandJobId,
        outcome: CommandOutcome,
    ) -> Result<(), roostbot_agent::tool::ToolError> {
        // `false` = 已经被别处收口过（等待器 vs 未来的兜底）：不是错误。
        CommandJobRepo::finish(
            &self.pool,
            id,
            outcome.status.as_str(),
            outcome.exit_code,
            &outcome.stdout_tail,
            &outcome.stderr_tail,
        )
        .await
        .map_err(|err| store_error(&err))?;
        Ok(())
    }

    async fn claim_finished(
        &self,
        limit: usize,
    ) -> Result<Vec<CommandJob>, roostbot_agent::tool::ToolError> {
        CommandJobRepo::claim_finished(&self.pool, i64::try_from(limit).unwrap_or(i64::MAX))
            .await
            .map(|rows| rows.into_iter().map(row_to_job).collect())
            .map_err(|err| store_error(&err))
    }

    async fn claim_still_running(
        &self,
        grace: Duration,
        limit: usize,
    ) -> Result<Vec<CommandJob>, roostbot_agent::tool::ToolError> {
        CommandJobRepo::claim_still_running(
            &self.pool,
            i64::try_from(grace.as_secs()).unwrap_or(0),
            i64::try_from(limit).unwrap_or(i64::MAX),
        )
        .await
        .map(|rows| rows.into_iter().map(row_to_job).collect())
        .map_err(|err| store_error(&err))
    }

    async fn list_by_thread(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<Vec<CommandJob>, roostbot_agent::tool::ToolError> {
        CommandJobRepo::list_by_thread(
            &self.pool,
            thread_id.as_uuid(),
            i64::try_from(limit).unwrap_or(i64::MAX),
        )
        .await
        .map(|rows| rows.into_iter().map(row_to_job).collect())
        .map_err(|err| store_error(&err))
    }

    async fn find_in_thread(
        &self,
        thread_id: ThreadId,
        id: CommandJobId,
    ) -> Result<Option<CommandJob>, roostbot_agent::tool::ToolError> {
        CommandJobRepo::find_in_thread(&self.pool, thread_id.as_uuid(), id)
            .await
            .map(|row| row.map(row_to_job))
            .map_err(|err| store_error(&err))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use roostbot_core::{RunId, ThreadId, TurnId, WorkspaceId};
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::{ItemKind, ItemStatus, ThreadSettings};
    use roostbot_store::MemoryThreadStore;
    use roostbot_tools::{CommandStatus, MemoryCommandJobStore, NewCommandJob};

    use super::*;

    struct Fixture {
        threads: Arc<MemoryThreadStore>,
        jobs: Arc<MemoryCommandJobStore>,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: TurnId,
    }

    async fn fixture() -> Fixture {
        let threads = Arc::new(MemoryThreadStore::new());
        let thread_id = ThreadId::now();
        threads
            .create(
                Thread {
                    id: thread_id,
                    bot_id: None,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-1",
            )
            .await
            .unwrap();
        Fixture {
            threads,
            jobs: Arc::new(MemoryCommandJobStore::new()),
            thread_id,
            run_id: RunId::now(),
            turn_id: TurnId::now(),
        }
    }

    async fn start_job(fixture: &Fixture, wait_secs: u64) -> CommandJobId {
        let id = uuid::Uuid::now_v7();
        fixture
            .jobs
            .start(NewCommandJob {
                id,
                thread_id: fixture.thread_id,
                run_id: fixture.run_id,
                turn_id: Some(fixture.turn_id),
                command: "npm install".to_owned(),
                wait_secs,
            })
            .await
            .unwrap();
        id
    }

    /// 7：running → done 之后，watcher 把结果回写成**一个** `command_output` item；
    /// 再扫一轮不会重复写（认领是原子的）。
    #[tokio::test]
    async fn finished_job_is_written_back_once() {
        let fixture = fixture().await;
        let id = start_job(&fixture, 1).await;
        // 还没结束：两轮 watcher 都不该写终态 item（wait+grace 未到）。
        let first = watch_once(fixture.jobs.as_ref(), fixture.threads.as_ref())
            .await
            .unwrap();
        assert_eq!(first.finished, 0);

        fixture
            .jobs
            .finish(
                id,
                CommandOutcome {
                    status: CommandStatus::Done,
                    exit_code: Some(0),
                    stdout_tail: "added 42 packages\n".to_owned(),
                    stderr_tail: String::new(),
                },
            )
            .await
            .unwrap();

        let summary = watch_once(fixture.jobs.as_ref(), fixture.threads.as_ref())
            .await
            .unwrap();
        assert_eq!(summary.finished, 1);
        assert_eq!(summary.skipped, 0);

        let stored = fixture.threads.load(fixture.thread_id).await.unwrap();
        let items: Vec<_> = stored
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::CommandOutput { .. }))
            .collect();
        assert_eq!(items.len(), 1, "一条命令只对应一个 item");
        let item = items[0];
        assert_eq!(item.id, ItemId::from_uuid(id), "item id 由 job id 派生");
        assert_eq!(item.turn_id, fixture.turn_id);
        assert_eq!(item.status, ItemStatus::Completed);
        match &item.kind {
            ItemKind::CommandOutput {
                job_id,
                status,
                exit_code,
                stdout_tail,
                still_running,
            } => {
                assert_eq!(job_id, &id.to_string());
                assert_eq!(status, "done");
                assert_eq!(*exit_code, Some(0));
                assert_eq!(stdout_tail, "added 42 packages\n");
                assert!(!still_running);
            }
            other => panic!("应回写 command_output，得到 {other:?}"),
        }

        // 再扫一轮：已经认领过，不重复写（也不新增第二条）。
        let again = watch_once(fixture.jobs.as_ref(), fixture.threads.as_ref())
            .await
            .unwrap();
        assert_eq!(again, WatchSummary::default());
        let stored = fixture.threads.load(fixture.thread_id).await.unwrap();
        assert_eq!(stored.items.len(), 1);
    }

    /// 取消语义的**标注**：回合结束了但命令还在跑 → 先写一条 `still_running`，
    /// 结束之后再 upsert 同一个 item（不是新增一条）。
    #[tokio::test]
    async fn running_job_is_flagged_then_updated_in_place() {
        let fixture = fixture().await;
        // wait_secs=0：交棒行立刻满足"跑得比 wait 久"。
        let id = start_job(&fixture, 0).await;

        let summary = watch_once_with_grace(
            fixture.jobs.as_ref(),
            fixture.threads.as_ref(),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(summary.still_running, 1);

        let stored = fixture.threads.load(fixture.thread_id).await.unwrap();
        assert_eq!(stored.items.len(), 1);
        let item = &stored.items[0];
        assert_eq!(item.status, ItemStatus::Started);
        match &item.kind {
            ItemKind::CommandOutput {
                status,
                still_running,
                exit_code,
                ..
            } => {
                assert_eq!(status, "running");
                assert!(still_running, "必须标注 job 仍在运行");
                assert_eq!(*exit_code, None);
            }
            other => panic!("应回写 command_output，得到 {other:?}"),
        }

        // 结束：同一条 item 被 upsert 成终态。
        fixture
            .jobs
            .finish(
                id,
                CommandOutcome {
                    status: CommandStatus::Failed,
                    exit_code: Some(1),
                    stdout_tail: String::new(),
                    stderr_tail: "boom\n".to_owned(),
                },
            )
            .await
            .unwrap();
        let summary = watch_once_with_grace(
            fixture.jobs.as_ref(),
            fixture.threads.as_ref(),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(summary.finished, 1);
        let stored = fixture.threads.load(fixture.thread_id).await.unwrap();
        assert_eq!(stored.items.len(), 1, "终态是 upsert，不是新 item");
        let item = &stored.items[0];
        assert_eq!(item.status, ItemStatus::Failed);
        assert!(matches!(
            &item.kind,
            ItemKind::CommandOutput {
                status,
                exit_code: Some(1),
                still_running: false,
                ..
            } if status == "failed"
        ));
    }

    /// 没有回合归属的行（直接调用）不回写 item——没有 turn 可挂。
    #[tokio::test]
    async fn job_without_a_turn_is_skipped() {
        let fixture = fixture().await;
        let id = uuid::Uuid::now_v7();
        fixture
            .jobs
            .start(NewCommandJob {
                id,
                thread_id: fixture.thread_id,
                run_id: fixture.run_id,
                turn_id: None,
                command: "echo hi".to_owned(),
                wait_secs: 0,
            })
            .await
            .unwrap();
        fixture
            .jobs
            .finish(
                id,
                CommandOutcome {
                    status: CommandStatus::Done,
                    exit_code: Some(0),
                    stdout_tail: String::new(),
                    stderr_tail: String::new(),
                },
            )
            .await
            .unwrap();
        let summary = watch_once(fixture.jobs.as_ref(), fixture.threads.as_ref())
            .await
            .unwrap();
        assert_eq!(summary.finished, 0);
        assert_eq!(summary.skipped, 1);
        let stored = fixture.threads.load(fixture.thread_id).await.unwrap();
        assert!(stored.items.is_empty());
    }

    #[test]
    fn grace_is_long_enough_to_avoid_double_writes() {
        // 提醒阈值必须明显大于交棒等待上限的抖动，否则每条正常命令都会先刷一条
        // "仍在运行"再刷终态。这里只钉"不是 0"与一个宽松下界。
        assert!(STALE_GRACE >= Duration::from_secs(30));
        assert_eq!(WATCH_LIMIT, 50);
    }
}

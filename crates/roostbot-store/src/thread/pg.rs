//! 线程存储的 Postgres 实现：包一层 `PgPool` + `roostbot-db` 的仓储。
//!
//! 与内存实现的差异（也是待补的契约缺口）：
//! - 没有 `turns` 表，`StoredThread.turns` 恒为空；turn 的终态只体现在
//!   `runs.status`（`TurnFinished` → `RunRepo::finalize`）。
//!
//! `parent_thread_id` 从迁移 `0014_share_links.sql` 起落库（子代理的只读查询
//! 依赖它）；子代理就是另一个 thread（ADR 0006），所以没有单独的 agent 表。

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_db::{
    ForkResult, ItemRepo, NewRunWaitRow, RewindResult, RunRepo, RunStatusDb, RunWaitRepo,
    RunWaitRow, ThreadRepo,
};
use roostbot_protocol::item::ItemId;
use roostbot_protocol::{Thread, TurnStatus};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    DeleteOutcome, ForkOutcome, INTERRUPTED_ITEM_MESSAGE, LatestRun, NewRunWait, PageCursor,
    ReapedRun, RewindOutcome, RunWait, RunWaitStatus, StoredPage, ThreadCursor, ThreadEvent,
    ThreadStats, ThreadStore, ThreadSummary, ThreadUsageFacts, TurnRun,
};
use crate::{StoreError, StoredThread};

/// 单次加载的历史上限。超过这个量应当走压缩 / 分页（尚未实现）。
const DEFAULT_ITEM_LIMIT: usize = 5_000;

#[derive(Debug, Clone)]
pub struct PgThreadStore {
    pool: PgPool,
}

impl PgThreadStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = &err
        && database.code().as_deref() == Some("23505")
    {
        return StoreError::Conflict(err.to_string());
    }
    StoreError::Unavailable(err.to_string())
}

const fn run_status(status: TurnStatus) -> RunStatusDb {
    match status {
        TurnStatus::Running => RunStatusDb::Running,
        TurnStatus::Completed => RunStatusDb::Completed,
        TurnStatus::Failed => RunStatusDb::Failed,
        TurnStatus::Cancelled => RunStatusDb::Cancelled,
        TurnStatus::Interrupted => RunStatusDb::Interrupted,
    }
}

/// `runs.status` → 协议 turn 状态（running 的回合也算一个显式状态）。
const fn turn_status(status: RunStatusDb) -> TurnStatus {
    match status {
        RunStatusDb::Running | RunStatusDb::Queued => TurnStatus::Running,
        RunStatusDb::Completed => TurnStatus::Completed,
        RunStatusDb::Failed => TurnStatus::Failed,
        RunStatusDb::Cancelled => TurnStatus::Cancelled,
        RunStatusDb::Interrupted => TurnStatus::Interrupted,
    }
}

/// `run_waits` 行 → 领域类型（issue #81）。
fn run_wait_from_row(row: RunWaitRow) -> RunWait {
    RunWait {
        id: row.id,
        parent_run_id: RunId::from_uuid(row.parent_run_id),
        parent_thread_id: ThreadId::from_uuid(row.parent_thread_id),
        parent_turn_id: TurnId::from_uuid(row.parent_turn_id),
        child_run_id: RunId::from_uuid(row.child_run_id),
        child_thread_id: ThreadId::from_uuid(row.child_thread_id),
        agent_name: row.agent_name,
        tool_call_id: row.tool_call_id,
        tool_name: row.tool_name,
        tool_args: row.tool_args,
        deadline_at: row.deadline_at,
        // 未知状态按 waiting 处理：读路径把坏数据当成"还需要被唤醒"，
        // 比当成 done 安全（最坏多等一轮超时，不会丢等待）。
        status: RunWaitStatus::parse(&row.status).unwrap_or(RunWaitStatus::Waiting),
        outcome: row.outcome,
        summary: row.summary,
        available_at: row.available_at,
        claimed_at: row.claimed_at,
        claimed_by: row.claimed_by,
        resumed_run_id: row.resumed_run_id.map(RunId::from_uuid),
    }
}

fn summary_from_row(row: &roostbot_db::repo::threads::ThreadRow) -> ThreadSummary {
    ThreadSummary {
        thread: thread_from_row(row),
        archived: row.archived_at.is_some(),
        pinned: row.pinned,
    }
}

#[async_trait]
impl ThreadStore for PgThreadStore {
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError> {
        ThreadRepo::upsert(
            &self.pool,
            thread.id,
            user_id,
            thread.title.as_deref(),
            // nil UUID 视为"未指定工作区"，落库为 NULL。
            (!thread.workspace_id.as_uuid().is_nil()).then_some(thread.workspace_id.as_uuid()),
            thread.parent_thread_id.map(|parent| parent.as_uuid()),
            thread.bot_id.map(|bot| bot.as_uuid()),
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError> {
        let Some(row) = ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        else {
            return Err(StoreError::NotFound(thread_id));
        };
        let items = ItemRepo::list_by_thread(&self.pool, thread_id, None, DEFAULT_ITEM_LIMIT)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(StoredThread {
            thread: Some(thread_from_row(&row)),
            turns: Vec::new(),
            items,
        })
    }

    async fn load_thread(&self, thread_id: ThreadId) -> Result<Option<Thread>, StoreError> {
        let row = ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(row.as_ref().map(thread_from_row))
    }

    async fn load_tail(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<StoredThread, StoreError> {
        let Some(row) = ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        else {
            return Err(StoreError::NotFound(thread_id));
        };
        let mut items = ItemRepo::list_tail(&self.pool, thread_id, limit)
            .await
            .map_err(|err| db_error(&err))?;
        // 会话级 system 可能早于窗口：补在最前（与内存实现的 `tail_window` 一致）。
        let first_system = ItemRepo::first_system(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        if let Some(system) = first_system
            && items.first().is_none_or(|item| item.id != system.id)
        {
            items.insert(0, system);
        }
        Ok(StoredThread {
            thread: Some(thread_from_row(&row)),
            turns: Vec::new(),
            items,
        })
    }

    async fn load_page(
        &self,
        thread_id: ThreadId,
        cursor: PageCursor,
        limit: usize,
    ) -> Result<StoredPage, StoreError> {
        let Some(row) = ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        else {
            return Err(StoreError::NotFound(thread_id));
        };
        // 只读一页：SQL 里 `order by seq … limit`，不再 load 整条线程。
        let page = ItemRepo::list_page(
            &self.pool,
            thread_id,
            roostbot_db::repo::items::ItemPageCursor {
                after: cursor.after,
                before: cursor.before,
            },
            limit,
        )
        .await
        .map_err(|err| db_error(&err))?;
        // 收尾逻辑与内存实现共用：裁掉多取的一条、算 next/prev 游标。
        let (items, next_cursor, prev_cursor) = super::finish_page(
            page.items,
            page.has_older,
            page.has_newer,
            cursor.after.is_some(),
            limit,
        );
        Ok(StoredPage {
            thread: Some(thread_from_row(&row)),
            pinned: row.pinned,
            items,
            next_cursor,
            prev_cursor,
        })
    }

    async fn last_system_message(
        &self,
        thread_id: ThreadId,
        skip_prefix: Option<&str>,
    ) -> Result<Option<String>, StoreError> {
        ItemRepo::last_system_text(&self.pool, thread_id, skip_prefix)
            .await
            .map_err(|err| db_error(&err))
    }

    /// 每条 turn 的首个 seq：一条 `group by turn_id` 的聚合，不读整条线程。
    ///
    /// `min(seq)` 的升序就是回合的阅读顺序，与 `derive_turns` 的 `turn_index`
    /// 同源（1 起）。空线程返回空表（不是 NotFound）。
    async fn turn_start_seqs(&self, thread_id: ThreadId) -> Result<Vec<(TurnId, u64)>, StoreError> {
        ItemRepo::turn_start_seqs(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError> {
        match event {
            // turn 没有独立的表：起跑时保证 run 行存在（items.run_id 有外键）。
            // `TurnStarted` 把 `turn_id` 补到 run 行上，interrupt / status 才能反查。
            ThreadEvent::TurnStarted(turn) => {
                RunRepo::start_with_id(&self.pool, turn.run_id, thread_id, Some(turn.id))
                    .await
                    .map_err(|err| db_error(&err))
            }
            ThreadEvent::ItemUpserted { run_id, item } => {
                ItemRepo::upsert(&self.pool, thread_id, run_id, &item)
                    .await
                    .map_err(|err| db_error(&err))
            }
            ThreadEvent::ItemsUpserted { run_id, items } => {
                ItemRepo::upsert_many(&self.pool, thread_id, run_id, &items)
                    .await
                    .map_err(|err| db_error(&err))
            }
            ThreadEvent::TurnFinished {
                run_id,
                status,
                usage,
                ..
            } => {
                let usage = usage.map(|usage| roostbot_db::repo::runs::usage_json(&usage));
                RunRepo::finalize(&self.pool, run_id, run_status(status), None, usage.as_ref())
                    .await
                    .map(|_| ())
                    .map_err(|err| db_error(&err))
            }
        }
    }

    // trait 签名要求 items 按值；这里只是把它交给同事务的批量写入。
    #[allow(clippy::needless_pass_by_value)]
    async fn append_compaction(
        &self,
        thread_id: ThreadId,
        expected_run: RunId,
        expected_tail: Option<roostbot_core::ItemId>,
        expected_fingerprint: u64,
        items: Vec<roostbot_protocol::item::Item>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        // 串行化点：所有 item 写入都会在事务里 `update threads set next_seq = …`
        // 锁住这一行。先拿行锁 → 并发 writer 要么先提交（下面四个校验看得到），
        // 要么排在本事务提交之后（摘要排在它前面，历史顺序仍然正确）。
        // `deleted_at is null` 与内存实现一致：读取快照后被软删的线程不能
        // 通过锁检查再写压缩 item。
        let exists: Option<(Uuid,)> = sqlx::query_as(
            "select id from threads where id = $1 and deleted_at is null for update",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        if exists.is_none() {
            return Err(StoreError::NotFound(thread_id));
        }
        let running: Option<(Uuid,)> = sqlx::query_as(
            "select id from runs where thread_id = $1 and status = 'running' limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        if running.is_some() {
            return Err(StoreError::Conflict(
                "线程正在跑：压缩写入被拒绝".to_owned(),
            ));
        }
        let latest: Option<(Uuid,)> = sqlx::query_as(
            "select id from runs where thread_id = $1 order by started_at desc, id desc limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        if latest.map(|(id,)| RunId::from_uuid(id)) != Some(expected_run) {
            return Err(StoreError::Conflict("压缩快照之后起了新的 run".to_owned()));
        }
        let tail: Option<(Uuid,)> = sqlx::query_as(
            "select item_id from items where thread_id = $1 order by seq desc limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        if tail.map(|(id,)| id) != expected_tail.map(|id| id.as_uuid()) {
            return Err(StoreError::Conflict("压缩快照之后历史又变了".to_owned()));
        }
        // 内容指纹：id / 尾部不变、但某个 item 被原地更新（流式收尾 / 作业刷新 /
        // 审批回写）时也必须拒绝——只比尾部 id 挡不住这种变化。
        let current = ItemRepo::list_all_in_tx(&mut tx, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        if super::history_fingerprint(&current) != expected_fingerprint {
            return Err(StoreError::Conflict("压缩快照之后历史内容变了".to_owned()));
        }
        ItemRepo::upsert_many_in_tx(&mut tx, thread_id, expected_run, &items)
            .await
            .map_err(|err| db_error(&err))?;
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(())
    }

    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError> {
        let rows = ThreadRepo::list(&self.pool, limit)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(|row| thread_from_row(&row)).collect())
    }

    async fn usage_facts(&self, thread_id: ThreadId) -> Result<ThreadUsageFacts, StoreError> {
        let (turns, usages) = RunRepo::thread_usage_rows(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(ThreadUsageFacts {
            turns: u32::try_from(turns).unwrap_or(u32::MAX),
            // 解析失败（半个 JSON / 未知形状）按"这个 run 没有用量"处理：
            // 一个观察用的状态栏不该因为一条旧行 500。
            usages: usages
                .into_iter()
                .map(|usage| usage.and_then(|value| serde_json::from_value(value).ok()))
                .collect(),
        })
    }

    async fn list_children(
        &self,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<Thread>, StoreError> {
        let rows = ThreadRepo::list_children(&self.pool, user_id, parent, limit)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(|row| thread_from_row(&row)).collect())
    }
    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError> {
        // 先锁线程行再插 run：fork / rewind 用同一把行锁，于是"检查没有 running"
        // 与"起回合"不会交错（否则 fork 可能复制到半个回合）。
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        if !ThreadRepo::lock_live_tx(&mut tx, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        {
            return Err(StoreError::NotFound(thread_id));
        }
        // 权威在数据库：部分唯一索引 `runs_one_running_per_thread`。
        // 唯一冲突 = 该线程已有在跑的回合 → 409 turn_in_progress。
        match RunRepo::start_with_id_tx(&mut tx, run_id, thread_id, None).await {
            Ok(()) => tx.commit().await.map_err(|err| db_error(&err)),
            Err(err) if is_unique_violation(&err) => {
                Err(StoreError::Conflict("该线程已有在跑的回合".to_owned()))
            }
            Err(err) => Err(db_error(&err)),
        }
    }
    async fn begin_retry_run(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        retried_turn_id: TurnId,
    ) -> Result<(), StoreError> {
        // 两种唯一冲突都翻成 Conflict，由调用方用 `retry_run_for_turn` 区分：
        // - `runs_retry_of_turn`：这个失败 turn 已经重试过（409 retry_already_started）；
        // - `runs_one_running_per_thread`：线程正忙（409 turn_in_progress）。
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        if !ThreadRepo::lock_live_tx(&mut tx, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        {
            return Err(StoreError::NotFound(thread_id));
        }
        match RunRepo::start_retry_with_id_tx(&mut tx, run_id, thread_id, retried_turn_id).await {
            Ok(true) => tx.commit().await.map_err(|err| db_error(&err)),
            // 锁内复核失败：路由层检查之后、拿到线程锁之前，rewind 把这个 turn
            // 截掉了（截断会清空对应 run 的 `turn_id`）。不能落一条引用已截掉
            // turn 的 retry run。
            Ok(false) => Err(StoreError::Conflict("重试的回合已被回溯截掉".to_owned())),
            Err(err) if is_unique_violation(&err) => {
                Err(StoreError::Conflict("重试回合冲突".to_owned()))
            }
            Err(err) => Err(db_error(&err)),
        }
    }
    async fn latest_run(&self, thread_id: ThreadId) -> Result<Option<LatestRun>, StoreError> {
        let run = RunRepo::latest_for_thread(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(run.map(|run| LatestRun {
            run_id: RunId::from_uuid(run.id),
            turn_id: run.turn_id.map(TurnId::from_uuid),
            status: turn_status(RunStatusDb::parse(&run.status)),
            retry_of_turn_id: run.retry_of_turn_id.map(TurnId::from_uuid),
        }))
    }
    async fn retry_run_for_turn(
        &self,
        thread_id: ThreadId,
        retried_turn_id: TurnId,
    ) -> Result<Option<RunId>, StoreError> {
        RunRepo::retry_for_turn(&self.pool, thread_id, retried_turn_id)
            .await
            .map(|run| run.map(|run| RunId::from_uuid(run.id)))
            .map_err(|err| db_error(&err))
    }
    async fn turn_prompt(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<String>, StoreError> {
        ItemRepo::first_user_text(&self.pool, thread_id, turn_id)
            .await
            .map_err(|err| db_error(&err))
    }
    async fn heartbeat_run(&self, run_id: RunId) -> Result<bool, StoreError> {
        RunRepo::heartbeat(&self.pool, run_id)
            .await
            .map_err(|err| db_error(&err))
    }
    async fn reap_stale_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        lease: chrono::TimeDelta,
    ) -> Result<Vec<ReapedRun>, StoreError> {
        // 收口 runs + 写历史 item 在同一个事务里（见 `RunRepo::reap_stale` 的文档）：
        // 多进程同时扫时条件 UPDATE 保证只有一次生效。
        let reaped = RunRepo::reap_stale(&self.pool, now, lease, INTERRUPTED_ITEM_MESSAGE)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(reaped
            .into_iter()
            .map(|run| ReapedRun {
                run_id: RunId::from_uuid(run.run_id),
                thread_id: ThreadId::from_uuid(run.thread_id),
                turn_id: run.turn_id.map(TurnId::from_uuid),
            })
            .collect())
    }

    async fn record_run_wait(&self, wait: NewRunWait) -> Result<RunWait, StoreError> {
        let new = NewRunWaitRow {
            parent_run_id: wait.parent_run_id.as_uuid(),
            parent_thread_id: wait.parent_thread_id.as_uuid(),
            parent_turn_id: wait.parent_turn_id.as_uuid(),
            child_run_id: wait.child_run_id.as_uuid(),
            child_thread_id: wait.child_thread_id.as_uuid(),
            agent_name: wait.agent_name,
            tool_call_id: wait.tool_call_id,
            tool_name: wait.tool_name,
            tool_args: wait.tool_args,
            deadline_at: wait.deadline_at,
        };
        RunWaitRepo::record(&self.pool, &new, chrono::Utc::now())
            .await
            .map(run_wait_from_row)
            .map_err(|err| db_error(&err))
    }

    async fn ready_run_wait(
        &self,
        child_run_id: RunId,
        outcome: &str,
        summary: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError> {
        RunWaitRepo::ready_by_child_run(&self.pool, child_run_id.as_uuid(), outcome, summary, now)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn claim_run_wait(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        stale_before: chrono::DateTime<chrono::Utc>,
        worker: &str,
    ) -> Result<Option<RunWait>, StoreError> {
        RunWaitRepo::claim(&self.pool, now, stale_before, worker)
            .await
            .map(|row| row.map(run_wait_from_row))
            .map_err(|err| db_error(&err))
    }

    async fn finish_run_wait(
        &self,
        id: Uuid,
        resumed_run_id: Option<RunId>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StoreError> {
        RunWaitRepo::finish(
            &self.pool,
            id,
            resumed_run_id.map(|run_id| run_id.as_uuid()),
            now,
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn release_run_wait(
        &self,
        id: Uuid,
        available_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StoreError> {
        RunWaitRepo::release(&self.pool, id, available_at, now)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn run_wait_for_parent_run(
        &self,
        parent_run_id: RunId,
    ) -> Result<Option<RunWait>, StoreError> {
        RunWaitRepo::by_parent_run(&self.pool, parent_run_id)
            .await
            .map(|row| row.map(run_wait_from_row))
            .map_err(|err| db_error(&err))
    }

    async fn run_status(&self, run_id: RunId) -> Result<Option<TurnStatus>, StoreError> {
        let run = RunRepo::get(&self.pool, run_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(run.map(|run| turn_status(RunStatusDb::parse(&run.status))))
    }
    async fn set_settings(
        &self,
        thread_id: ThreadId,
        settings: roostbot_protocol::item::ThreadSettings,
    ) -> Result<(), StoreError> {
        let payload = serde_json::to_value(&settings)
            .map_err(|err| StoreError::Unavailable(format!("设置序列化失败: {err}")))?;
        let affected =
            sqlx::query("update threads set settings = $2, updated_at = now() where id = $1")
                .bind(thread_id.as_uuid())
                .bind(payload)
                .execute(&self.pool)
                .await
                .map_err(|err| db_error(&err))?
                .rows_affected();
        if affected == 0 {
            return Err(StoreError::NotFound(thread_id));
        }
        Ok(())
    }

    async fn set_skills_hash(&self, thread_id: ThreadId, hash: &str) -> Result<(), StoreError> {
        // 用 JSONB 合并而不是整对象覆盖：并发读改写不会把 `model` 等其它设置
        // 抹掉（`set_settings` 是整对象覆盖，不能在这里复用）。
        let affected = sqlx::query(
            "update threads set settings = settings || jsonb_build_object('skills_hash', $2::text) \
             where id = $1",
        )
        .bind(thread_id.as_uuid())
        .bind(hash)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?
        .rows_affected();
        if affected == 0 {
            return Err(StoreError::NotFound(thread_id));
        }
        Ok(())
    }

    async fn add_skills_loaded(
        &self,
        thread_id: ThreadId,
        names: &[String],
    ) -> Result<(), StoreError> {
        // 空列表不写库：没读到新技能时不该制造一次 UPDATE（也不该刷新 updated_at）。
        if names.is_empty() {
            return Ok(());
        }
        // 一条原子 UPDATE 完成"读旧数组 → 并上新名字 → 去重 → 写回"：
        // 并发写同一线程不会互相覆盖（整对象 `set_settings` 做不到这一点）。
        let added = serde_json::to_value(names)
            .map_err(|err| StoreError::Unavailable(format!("已加载技能序列化失败: {err}")))?;
        let affected = sqlx::query(
            "update threads set settings = settings || jsonb_build_object(
                 'skills_loaded',
                 coalesce((
                     select jsonb_agg(distinct elem.value order by elem.value)
                     from jsonb_array_elements_text(
                         coalesce(settings->'skills_loaded', '[]'::jsonb) || $2::jsonb
                     ) as elem(value)
                 ), '[]'::jsonb)
             ) where id = $1",
        )
        .bind(thread_id.as_uuid())
        .bind(added)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?
        .rows_affected();
        if affected == 0 {
            return Err(StoreError::NotFound(thread_id));
        }
        Ok(())
    }

    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        Ok(ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(|row| row.user_id))
    }

    async fn stamp_bot(
        &self,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, StoreError> {
        // 权威在 SQL：`where bot_id is null` 就是"只盖一次"。
        ThreadRepo::stamp_bot(&self.pool, thread_id, bot_id, force)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn detach_parent(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        ThreadRepo::detach_parent(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))
    }

    async fn deleted(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        ThreadRepo::is_deleted(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn list_page(
        &self,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let rows = ThreadRepo::list_page(
            &self.pool,
            user_id,
            limit,
            cursor.map(|cursor| roostbot_db::ThreadCursor {
                updated_at: cursor.updated_at,
                id: cursor.id.as_uuid(),
            }),
            archived,
            workspace_id,
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(rows.iter().map(summary_from_row).collect())
    }

    async fn update_thread(
        &self,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<ThreadSummary, StoreError> {
        let row = ThreadRepo::update(&self.pool, thread_id, title, archived, pinned)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(summary_from_row(&row))
    }

    async fn soft_delete(&self, thread_id: ThreadId) -> Result<DeleteOutcome, StoreError> {
        if ThreadRepo::soft_delete(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        {
            return Ok(DeleteOutcome::Deleted);
        }
        if ThreadRepo::has_running(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
        {
            return Ok(DeleteOutcome::Busy);
        }
        Ok(DeleteOutcome::NotFound)
    }

    async fn run_for_turn(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<TurnRun>, StoreError> {
        Ok(RunRepo::run_for_turn(&self.pool, thread_id, turn_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(|run| TurnRun {
                run_id: RunId::from_uuid(run.id),
                status: turn_status(RunStatusDb::parse(&run.status)),
            }))
    }

    async fn running_run(&self, thread_id: ThreadId) -> Result<Option<RunId>, StoreError> {
        RunRepo::running_for_thread(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn run_thread(&self, run_id: RunId) -> Result<Option<ThreadId>, StoreError> {
        RunRepo::thread_of(&self.pool, run_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn workspace_has_running_run(
        &self,
        workspace_id: roostbot_core::WorkspaceId,
    ) -> Result<bool, StoreError> {
        sqlx::query_scalar::<_, bool>(
            "select exists ( \
                 select 1 from runs r join threads t on t.id = r.thread_id \
                 where t.workspace_id = $1 and t.deleted_at is null and r.status = 'running' \
             )",
        )
        .bind(workspace_id.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(|err| db_error(&err))
    }

    async fn stats(&self, thread_id: ThreadId) -> Result<ThreadStats, StoreError> {
        let row = ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or(StoreError::NotFound(thread_id))?;
        let count = ItemRepo::count_by_thread(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(ThreadStats {
            item_count: u64::try_from(count).unwrap_or(0),
            last_activity_at: Some(row.updated_at).filter(|value| !value.is_empty()),
        })
    }

    async fn fork_thread(
        &self,
        source_thread_id: ThreadId,
        from_item: ItemId,
        new_thread_id: ThreadId,
    ) -> Result<ForkOutcome, StoreError> {
        match ThreadRepo::fork(
            &self.pool,
            source_thread_id,
            from_item.as_uuid(),
            new_thread_id,
        )
        .await
        .map_err(|err| db_error(&err))?
        {
            ForkResult::Forked {
                thread,
                from_seq,
                item_count,
            } => Ok(ForkOutcome::Forked {
                // 线程行来自 fork 事务里的 `insert … returning`：提交后不再读库，
                // 避免"分叉已提交、返回路径却读失败"让调用方以为没分叉。
                thread: Box::new(thread_from_row(&thread)),
                from_seq: u64::try_from(from_seq).unwrap_or(0),
                item_count: u64::try_from(item_count).unwrap_or(0),
            }),
            ForkResult::Busy => Ok(ForkOutcome::Busy),
            ForkResult::ItemNotFound => Ok(ForkOutcome::ItemNotFound),
            ForkResult::ThreadNotFound => Err(StoreError::NotFound(source_thread_id)),
        }
    }

    async fn rewind_thread(
        &self,
        thread_id: ThreadId,
        to_item: ItemId,
    ) -> Result<RewindOutcome, StoreError> {
        match ThreadRepo::rewind(&self.pool, thread_id, to_item.as_uuid())
            .await
            .map_err(|err| db_error(&err))?
        {
            RewindResult::Rewound {
                to_seq,
                removed_items,
            } => Ok(RewindOutcome::Rewound {
                to_seq: u64::try_from(to_seq).unwrap_or(0),
                removed_items: u64::try_from(removed_items).unwrap_or(0),
            }),
            RewindResult::Busy => Ok(RewindOutcome::Busy),
            RewindResult::ItemNotFound => Ok(RewindOutcome::ItemNotFound),
            RewindResult::ThreadNotFound => Err(StoreError::NotFound(thread_id)),
        }
    }
}

/// 数据库行 → 协议线程。遗留行的 `workspace_id` 为空时用 nil UUID 占位。
fn thread_from_row(row: &roostbot_db::repo::threads::ThreadRow) -> Thread {
    use roostbot_protocol::item::ThreadSettings;
    let settings: ThreadSettings = serde_json::from_value(row.settings.clone()).unwrap_or_default();
    Thread {
        id: ThreadId::from_uuid(row.id),
        // 遗留行没有 workspace_id 时用 nil UUID——**不能**用 `now()`：
        // 那会让同一个线程每次读出来属于不同工作区。
        workspace_id: row.workspace_id.map_or_else(
            roostbot_core::WorkspaceId::default,
            roostbot_core::WorkspaceId::from_uuid,
        ),
        title: row.title.clone(),
        parent_thread_id: row.parent_thread_id.map(ThreadId::from_uuid),
        bot_id: row.bot_id.map(roostbot_core::BotId::from_uuid),
        settings,
        updated_at: row.updated_at.clone(),
    }
}

/// Postgres 唯一约束冲突。
fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

#[cfg(test)]
mod tests {
    use roostbot_core::ItemId;
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::{Item, ItemKind, ItemStatus, Turn, TurnStatus};

    use super::*;
    use crate::{HistoryProjection, ProjectionPolicy};
    use roostbot_core::{RunId, TurnId};

    fn test_thread(id: ThreadId, title: Option<&str>) -> Thread {
        Thread {
            id,
            workspace_id: roostbot_core::WorkspaceId::now(),
            title: title.map(ToOwned::to_owned),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: "2026-11-26T00:00:00Z".to_owned(),
        }
    }

    fn item(turn_id: TurnId, text: &str) -> Item {
        Item {
            seq: None,
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::UserMessage {
                text: text.into(),
                images: Vec::new(),
            },
        }
    }

    /// 需要真实数据库：`DATABASE_URL=… cargo test -p roostbot-store -- --ignored`
    #[tokio::test]
    #[ignore = "需要 DATABASE_URL 指向已迁移的库"]
    async fn pg_store_round_trip_keeps_position_order() {
        let url = std::env::var("DATABASE_URL").expect("需要 DATABASE_URL");
        let pool = PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");

        let store = PgThreadStore::new(pool.clone());
        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        store
            .create(test_thread(thread_id, Some("pg 测试")), "user-test")
            .await
            .expect("建线程");
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("建 run");
        for text in ["第一句", "第二句"] {
            store
                .append(
                    thread_id,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: item(turn_id, text),
                    },
                )
                .await
                .expect("写 item");
        }

        let stored = store.load(thread_id).await.expect("读历史");
        assert_eq!(stored.items.len(), 2);
        // 顺序必须与写入顺序一致（position 单调）。
        assert!(matches!(
            &stored.items[0].kind,
            ItemKind::UserMessage { text, .. } if text == "第一句"
        ));
        assert!(matches!(
            &stored.items[1].kind,
            ItemKind::UserMessage { text, .. } if text == "第二句"
        ));
        let messages = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
        assert_eq!(messages.len(), 2);

        // 清理：级联删掉 run / items。
        sqlx::query("delete from threads where id = $1")
            .bind(thread_id.as_uuid())
            .execute(&pool)
            .await
            .expect("清理测试数据");
        pool.close().await;
    }
}

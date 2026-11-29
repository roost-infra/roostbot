//! 线程存储的内存实现：契约测试与本地无数据库模式用。
//!
//! 语义与 Postgres 实现保持一致：
//! - `create` 幂等；
//! - `ItemUpserted` 按 `(thread_id, item_id)` 原地替换，**不改变 seq**
//!   （对应数据库里 seq 只在首次插入时分配）；
//! - `TurnFinished` 只改状态；
//! - `begin_run` 用每线程的"在跑集合"挡并发，对应数据库的部分唯一索引。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::ItemId;
use roostbot_protocol::{Item, Thread, Turn, TurnStatus};
use uuid::Uuid;

use roostbot_protocol::ItemKind;

use super::tail_window;
use super::{
    DeleteOutcome, ForkOutcome, INTERRUPTED_ITEM_MESSAGE, LatestRun, NewRunWait, PageCursor,
    ReapedRun, RewindOutcome, RunWait, RunWaitStatus, StoredPage, ThreadCursor, ThreadEvent,
    ThreadStats, ThreadStore, ThreadSummary, ThreadUsageFacts, TurnRun,
};
use crate::{StoreError, StoredThread};

/// 与 PG 的 `now()` 对齐：固定长度 RFC 3339（UTC、微秒），
/// 内存实现的 `(updated_at, id)` 游标才能直接按字符串比较。
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
pub struct MemoryThreadStore {
    threads: Mutex<HashMap<ThreadId, MemoryThread>>,
    /// park 等待行（issue #81）。独立锁：waker 只碰它，不阻塞历史读写。
    run_waits: Mutex<Vec<RunWait>>,
    /// rewind 审计（`thread_rewinds` 的内存投影，issue #195）。
    rewinds: Mutex<Vec<MemoryRewind>>,
}

/// 一次 rewind 的审计行（PG 表 `thread_rewinds` 的内存投影）。
#[derive(Debug, Clone)]
struct MemoryRewind {
    thread_id: ThreadId,
    user_id: String,
    to_item_id: ItemId,
    to_seq: u64,
    removed_items: u64,
}

#[derive(Debug, Default)]
struct MemoryThread {
    thread: Option<Thread>,
    /// 线程所有者；`create` 首次写入后不再改变（对应 PG 的 `on conflict` 只刷新时间）。
    owner: Option<String>,
    turns: Vec<Turn>,
    items: Vec<Item>,
    /// 每个线程的 seq 计数器（无空洞）。
    next_seq: u64,
    /// 在跑的 run（同一线程只允许一个）。
    running: Option<RunId>,
    /// 最后一次续租的时间（对应 PG 的 `runs.heartbeat_at`）。
    ///
    /// `begin_run` 时就写一次 = PG 的 `started_at` 兜底：刚准入还没有心跳的 run
    /// 也从"开始的那一刻"起算租约，不会因为心跳列是空的而永远不被清扫。
    heartbeat_at: Option<DateTime<Utc>>,
    /// 已归档（对应 PG 的 `archived_at is not null`）。
    archived: bool,
    /// 置顶（对应 PG 的 `threads.pinned`，迁移 `0044`）。
    pinned: bool,
    /// 软删时间；非空 = 不可见。
    deleted_at: Option<String>,
    /// 最后活动时间（对应 PG 的 `threads.updated_at`）。
    updated_at: String,
    /// `stamp_bot` 真正写到的次数（测试用：`Once` 的第二次不该再写）。
    stamps: usize,
    /// 每个 run 的终态用量，按落库顺序（对应 PG 的 `runs.usage`）。
    ///
    /// 按 `run_id` 幂等：同一 run 重复 `TurnFinished` 只更新、不追加，
    /// 否则重放会把 token 加两遍。`None` 也保留：它让「有回合但没有用量」
    /// 的失败路径在聚合里仍占一个位置（turns 与 run 数对得上）。
    usages: Vec<(RunId, Option<roostbot_core::Usage>)>,
    /// run 账本（对应 PG 的 `runs` 行）。按开始顺序保存，`latest_run` 取最后一条。
    ///
    /// 只记 retry 需要的最小字段：没有它，内存实现无法回答「最新一次尝试是
    /// 哪个、失没失败、重试的是哪个 turn」（issue #122）。
    runs: Vec<MemoryRun>,
}

/// 内存里的 run 账本行（PG `runs` 的投影）。
#[derive(Debug, Clone)]
struct MemoryRun {
    run_id: RunId,
    turn_id: Option<TurnId>,
    status: roostbot_protocol::TurnStatus,
    retry_of_turn_id: Option<TurnId>,
}

impl MemoryThreadStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试用：这条线程被盖过几次身份（对应 SQL 的 `rows_affected` 累计）。
    ///
    /// 只对内存实现有意义——它让"legacy 线程只被盖一次"可以断言成计数，
    /// 而不是间接观察 `bot_id` 有没有变（变了也可能被覆盖成同一个值）。
    #[must_use]
    pub fn stamp_writes(&self, thread_id: ThreadId) -> usize {
        self.threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .map_or(0, |entry| entry.stamps)
    }

    /// 测试用：这条线程最近一次心跳的时间（对应 PG 的 `runs.heartbeat_at`）。
    ///
    /// 心跳本身没有 HTTP 出口；单元测试要断言"真的把时间往前推了"，而不是只信
    /// `heartbeat_run` 返回了 `true`。
    #[must_use]
    pub fn last_heartbeat(&self, thread_id: ThreadId) -> Option<DateTime<Utc>> {
        self.threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .and_then(|entry| entry.heartbeat_at)
    }

    /// 测试用：该线程的 rewind 审计（对应 PG `thread_rewinds` 的
    /// `(user_id, to_item_id, to_seq, removed_items)`）。
    #[must_use]
    pub fn rewind_records(&self, thread_id: ThreadId) -> Vec<(String, ItemId, u64, u64)> {
        self.rewinds
            .lock()
            .expect("rewind 审计锁未被毒化")
            .iter()
            .filter(|record| record.thread_id == thread_id)
            .map(|record| {
                (
                    record.user_id.clone(),
                    record.to_item_id,
                    record.to_seq,
                    record.removed_items,
                )
            })
            .collect()
    }

    /// 测试用：该线程的 rewind 审计条数（对应 PG 的 `thread_rewinds`）。
    #[must_use]
    pub fn rewind_count(&self, thread_id: ThreadId) -> usize {
        self.rewind_records(thread_id).len()
    }
}

/// 按 id upsert 一条 item：已存在的只更新内容、**不改 seq**；新的才分配序号。
fn upsert_item(entry: &mut MemoryThread, item: Item) {
    if let Some(existing) = entry
        .items
        .iter_mut()
        .find(|existing| existing.id == item.id)
    {
        let seq = existing.seq;
        *existing = item;
        existing.seq = seq;
    } else {
        entry.next_seq += 1;
        let mut item = item;
        item.seq = Some(entry.next_seq);
        entry.items.push(item);
    }
}

#[async_trait]
impl ThreadStore for MemoryThreadStore {
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread.id).or_default();
        // 已存在时保留原来的 owner（与 PG 的 `on conflict … do update` 一致）。
        if entry.owner.is_none() {
            entry.owner = Some(user_id.to_owned());
        }
        entry.updated_at = now();
        // 已存在时保留原来的 title（POST 只带 id，不带 title）。
        match entry.thread.as_mut() {
            Some(existing) if thread.title.is_none() => {
                // 与 PG 的 `on conflict` 一致：`parent_thread_id` 只在首次插入时写入。
                // 子代理在后续回合会再走一次 `create`（`start_turn` 不带 parent），
                // 这里若直接覆盖就把父子关联丢了。
                existing.parent_thread_id = thread.parent_thread_id.or(existing.parent_thread_id);
                existing.updated_at.clone_from(&entry.updated_at);
            }
            _ => {
                let mut thread = thread;
                thread.updated_at.clone_from(&entry.updated_at);
                // 整体替换时保住已有身份：对应 PG 的 `bot_id = coalesce(...)`。
                if thread.bot_id.is_none() {
                    thread.bot_id = entry.thread.as_ref().and_then(|existing| existing.bot_id);
                }
                entry.thread = Some(thread);
            }
        }
        Ok(())
    }

    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(StoredThread {
            thread: entry.thread.clone(),
            turns: entry.turns.clone(),
            items: entry.items.clone(),
        })
    }

    async fn load_thread(&self, thread_id: ThreadId) -> Result<Option<Thread>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| entry.thread.clone()))
    }

    async fn load_tail(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<StoredThread, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        let items = tail_window(&entry.items, limit);
        Ok(StoredThread {
            thread: entry.thread.clone(),
            turns: entry.turns.clone(),
            items,
        })
    }

    async fn load_page(
        &self,
        thread_id: ThreadId,
        cursor: PageCursor,
        limit: usize,
    ) -> Result<StoredPage, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        // 选行与 PG 的 SQL 一一对应：最多 limit+1 条、统一升序。
        let selected = super::select_page_items(&entry.items, cursor, limit);
        let lo = selected.first().and_then(|item| item.seq);
        let hi = selected.last().and_then(|item| item.seq);
        // 与 SQL 的两个 exists 同义：相对**裁剪前**的页首/页尾判断。
        let has_older =
            lo.is_some_and(|lo| entry.items.iter().any(|item| item.seq.unwrap_or(0) < lo));
        let has_newer =
            hi.is_some_and(|hi| entry.items.iter().any(|item| item.seq.unwrap_or(0) > hi));
        // 裁剪与游标计算和 PG 共用同一份收尾逻辑，避免两边漂移。
        let (items, next_cursor, prev_cursor) = super::finish_page(
            selected,
            has_older,
            has_newer,
            cursor.after.is_some(),
            limit,
        );
        Ok(StoredPage {
            thread: entry.thread.clone(),
            pinned: entry.pinned,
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
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| {
                entry.items.iter().rev().find_map(|item| match &item.kind {
                    // 守卫不成立的 `SystemMessage`（时间戳）落到 `_` 分支 = 继续往前找。
                    ItemKind::SystemMessage { text }
                        if skip_prefix.is_none_or(|prefix| !text.starts_with(prefix)) =>
                    {
                        Some(text.clone())
                    }
                    _ => None,
                })
            }))
    }

    async fn turn_start_seqs(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<(roostbot_core::TurnId, u64)>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(super::turn_start_seqs(&entry.items))
    }

    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread_id).or_default();
        entry.updated_at = now();
        if let Some(thread) = entry.thread.as_mut() {
            thread.updated_at.clone_from(&entry.updated_at);
        }
        match event {
            ThreadEvent::TurnStarted(turn) => {
                if let Some(run) = entry.runs.iter_mut().find(|run| run.run_id == turn.run_id) {
                    run.turn_id = Some(turn.id);
                }
                if let Some(existing) = entry
                    .turns
                    .iter_mut()
                    .find(|existing| existing.id == turn.id)
                {
                    *existing = turn;
                } else {
                    entry.turns.push(turn);
                }
            }
            ThreadEvent::ItemsUpserted { items, .. } => {
                for item in items {
                    upsert_item(entry, item);
                }
            }
            ThreadEvent::ItemUpserted { item, .. } => upsert_item(entry, item),
            ThreadEvent::TurnFinished {
                run_id,
                turn_id,
                status,
                usage,
            } => {
                if let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == turn_id) {
                    turn.status = status;
                }
                if let Some(run) = entry.runs.iter_mut().find(|run| run.run_id == run_id) {
                    run.status = status;
                }
                entry.running = None;
                entry.heartbeat_at = None;
                if let Some(existing) = entry
                    .usages
                    .iter_mut()
                    .find(|(existing, _)| *existing == run_id)
                {
                    existing.1 = usage;
                } else {
                    entry.usages.push((run_id, usage));
                }
            }
        }
        Ok(())
    }

    async fn append_compaction(
        &self,
        thread_id: ThreadId,
        expected_run: RunId,
        expected_tail: Option<roostbot_core::ItemId>,
        expected_fingerprint: u64,
        items: Vec<Item>,
    ) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        // 与 PG 的四条校验逐条对应：running run / 最新 run / 历史尾部 / 内容指纹。
        if let Some(running) = entry.running {
            return Err(StoreError::Conflict(format!(
                "线程正在跑：压缩写入被拒绝（{running}）"
            )));
        }
        if entry.runs.last().map(|run| run.run_id) != Some(expected_run) {
            return Err(StoreError::Conflict("压缩快照之后起了新的 run".to_owned()));
        }
        if entry.items.last().map(|item| item.id) != expected_tail {
            return Err(StoreError::Conflict("压缩快照之后历史又变了".to_owned()));
        }
        if super::history_fingerprint(&entry.items) != expected_fingerprint {
            return Err(StoreError::Conflict("压缩快照之后历史内容变了".to_owned()));
        }
        entry.updated_at = now();
        if let Some(thread) = entry.thread.as_mut() {
            thread.updated_at.clone_from(&entry.updated_at);
        }
        for item in items {
            upsert_item(entry, item);
        }
        Ok(())
    }

    async fn usage_facts(&self, thread_id: ThreadId) -> Result<ThreadUsageFacts, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let Some(entry) = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
        else {
            return Ok(ThreadUsageFacts::default());
        };
        Ok(ThreadUsageFacts {
            turns: u32::try_from(entry.turns.len()).unwrap_or(u32::MAX),
            usages: entry
                .usages
                .iter()
                .map(|(_, usage)| usage.clone())
                .collect(),
        })
    }

    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads
            .values()
            .filter(|entry| entry.deleted_at.is_none())
            .filter_map(|entry| entry.thread.clone())
            .take(limit)
            .collect())
    }

    async fn list_children(
        &self,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<Thread>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let mut children: Vec<Thread> = threads
            .values()
            .filter(|entry| entry.deleted_at.is_none())
            .filter(|entry| entry.owner.as_deref() == Some(user_id))
            .filter_map(|entry| entry.thread.clone())
            .filter(|thread| thread.parent_thread_id.is_some())
            .filter(|thread| parent.is_none_or(|parent| thread.parent_thread_id == Some(parent)))
            .collect();
        // 与 PG 的 `order by updated_at desc` 一致；同时间戳按 id 稳定排序。
        children.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.to_string().cmp(&left.id.to_string()))
        });
        children.truncate(limit);
        Ok(children)
    }

    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread_id).or_default();
        if entry.deleted_at.is_some() {
            return Err(StoreError::NotFound(thread_id));
        }
        if let Some(running) = entry.running {
            return Err(StoreError::Conflict(format!(
                "线程已有在跑的回合: {running}"
            )));
        }
        entry.running = Some(run_id);
        // `begin_run` 就是租约的起点（PG 侧用 `coalesce(heartbeat_at, started_at)`）。
        entry.heartbeat_at = Some(Utc::now());
        entry.runs.push(MemoryRun {
            run_id,
            turn_id: None,
            status: roostbot_protocol::TurnStatus::Running,
            retry_of_turn_id: None,
        });
        Ok(())
    }

    async fn begin_retry_run(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        retried_turn_id: TurnId,
    ) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads.entry(thread_id).or_default();
        if entry.deleted_at.is_some() {
            return Err(StoreError::NotFound(thread_id));
        }
        // 与 PG `start_retry_with_id_tx` 的锁内复核同义：rewind 会把被截掉 turn
        // 在 run 上的 `turn_id` 置空，这样的 turn 不能再起 retry（否则会引用
        // 已经被删掉的历史）。路由层事务外的检查与这里之间可能插入一次 rewind。
        let retryable = entry
            .runs
            .iter()
            .any(|run| run.turn_id == Some(retried_turn_id) && run.status == TurnStatus::Failed);
        if !retryable {
            return Err(StoreError::Conflict(format!(
                "重试的回合已被截掉: {retried_turn_id}"
            )));
        }
        // 与 PG 的 `runs_retry_of_turn` 部分唯一索引同义：一个 turn 最多一个 retry。
        if entry
            .runs
            .iter()
            .any(|run| run.retry_of_turn_id == Some(retried_turn_id))
        {
            return Err(StoreError::Conflict(format!(
                "turn 已经重试过: {retried_turn_id}"
            )));
        }
        if let Some(running) = entry.running {
            return Err(StoreError::Conflict(format!(
                "线程已有在跑的回合: {running}"
            )));
        }
        entry.running = Some(run_id);
        entry.heartbeat_at = Some(Utc::now());
        entry.runs.push(MemoryRun {
            run_id,
            turn_id: None,
            status: roostbot_protocol::TurnStatus::Running,
            retry_of_turn_id: Some(retried_turn_id),
        });
        Ok(())
    }

    async fn latest_run(&self, thread_id: ThreadId) -> Result<Option<LatestRun>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.get(&thread_id).and_then(|entry| {
            entry.runs.last().map(|run| LatestRun {
                run_id: run.run_id,
                turn_id: run.turn_id,
                status: run.status,
                retry_of_turn_id: run.retry_of_turn_id,
            })
        }))
    }

    async fn retry_run_for_turn(
        &self,
        thread_id: ThreadId,
        retried_turn_id: TurnId,
    ) -> Result<Option<RunId>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.get(&thread_id).and_then(|entry| {
            entry
                .runs
                .iter()
                .find(|run| run.retry_of_turn_id == Some(retried_turn_id))
                .map(|run| run.run_id)
        }))
    }

    async fn turn_prompt(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<String>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.get(&thread_id).and_then(|entry| {
            entry.items.iter().find_map(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } if item.turn_id == turn_id => Some(text.clone()),
                _ => None,
            })
        }))
    }

    async fn heartbeat_run(&self, run_id: RunId) -> Result<bool, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        for entry in threads.values_mut() {
            if entry.deleted_at.is_none() && entry.running == Some(run_id) {
                entry.heartbeat_at = Some(Utc::now());
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn reap_stale_runs(
        &self,
        now: DateTime<Utc>,
        lease: TimeDelta,
    ) -> Result<Vec<ReapedRun>, StoreError> {
        let cutoff = now - lease;
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let mut reaped = Vec::new();
        for (thread_id, entry) in &mut *threads {
            if entry.deleted_at.is_some() {
                continue;
            }
            let Some(run_id) = entry.running else {
                continue;
            };
            // 与 PG 的 `coalesce(heartbeat_at, started_at)` 对齐：内存里
            // `begin_run` 一定写了 heartbeat_at，缺省兜底取 now（不误杀）。
            let last_seen = entry.heartbeat_at.unwrap_or(now);
            if last_seen >= cutoff {
                continue;
            }
            // 回合状态跟着收口：`GET /threads/{id}/turns` 与 run 终态必须一致。
            let turn = entry.turns.iter_mut().find(|turn| turn.run_id == run_id);
            let turn_id = match turn {
                Some(turn) => {
                    turn.status = roostbot_protocol::TurnStatus::Failed;
                    Some(turn.id)
                }
                None => None,
            };
            if let Some(run) = entry.runs.iter_mut().find(|run| run.run_id == run_id) {
                run.status = roostbot_protocol::TurnStatus::Failed;
            }
            // 历史里补一条解释（形状与 PG 侧同源：`roostbot_db` 的
            // `interrupted_item`），否则用户只看到一个没有结尾的回合。
            if let Some(turn_id) = turn_id {
                upsert_item(
                    entry,
                    roostbot_db::repo::runs::interrupted_item(turn_id, INTERRUPTED_ITEM_MESSAGE),
                );
            }
            entry.running = None;
            entry.heartbeat_at = None;
            entry.updated_at = now.to_rfc3339_opts(SecondsFormat::Micros, true);
            if let Some(thread) = entry.thread.as_mut() {
                thread.updated_at.clone_from(&entry.updated_at);
            }
            reaped.push(ReapedRun {
                run_id,
                thread_id: *thread_id,
                turn_id,
            });
        }
        // issue #81：收口的是子代理 run 时，等它的父回合要在同一把锁内变成可唤醒。
        if !reaped.is_empty() {
            let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
            for wait in &mut *waits {
                if wait.status == RunWaitStatus::Waiting
                    && reaped.iter().any(|run| run.run_id == wait.child_run_id)
                {
                    wait.status = RunWaitStatus::Ready;
                    wait.outcome = Some("interrupted".to_owned());
                    wait.summary =
                        Some(roostbot_db::repo::runs::WAIT_CHILD_INTERRUPTED_SUMMARY.to_owned());
                    wait.available_at = now;
                }
            }
        }
        Ok(reaped)
    }

    async fn record_run_wait(&self, wait: NewRunWait) -> Result<RunWait, StoreError> {
        let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
        if let Some(existing) = waits
            .iter()
            .find(|existing| existing.parent_run_id == wait.parent_run_id)
        {
            return Ok(existing.clone());
        }
        let at = Utc::now();
        let row = RunWait {
            id: Uuid::now_v7(),
            parent_run_id: wait.parent_run_id,
            parent_thread_id: wait.parent_thread_id,
            parent_turn_id: wait.parent_turn_id,
            child_run_id: wait.child_run_id,
            child_thread_id: wait.child_thread_id,
            agent_name: wait.agent_name,
            tool_call_id: wait.tool_call_id,
            tool_name: wait.tool_name,
            tool_args: wait.tool_args,
            deadline_at: wait.deadline_at,
            status: RunWaitStatus::Waiting,
            outcome: None,
            summary: None,
            available_at: at,
            claimed_at: None,
            claimed_by: None,
            resumed_run_id: None,
        };
        waits.push(row.clone());
        Ok(row)
    }

    async fn ready_run_wait(
        &self,
        child_run_id: RunId,
        outcome: &str,
        summary: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<u64, StoreError> {
        let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
        let mut updated = 0;
        for wait in &mut *waits {
            if wait.child_run_id == child_run_id && wait.status == RunWaitStatus::Waiting {
                wait.status = RunWaitStatus::Ready;
                wait.outcome = Some(outcome.to_owned());
                wait.summary = summary.map(ToOwned::to_owned);
                wait.available_at = now;
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn claim_run_wait(
        &self,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        worker: &str,
    ) -> Result<Option<RunWait>, StoreError> {
        let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
        let Some(wait) = waits.iter_mut().find(|wait| {
            if wait.available_at > now {
                return false;
            }
            match wait.status {
                RunWaitStatus::Ready => true,
                RunWaitStatus::Waiting => wait.deadline_at <= now,
                RunWaitStatus::Claimed => wait.claimed_at.is_some_and(|at| at < stale_before),
                RunWaitStatus::Done => false,
            }
        }) else {
            return Ok(None);
        };
        wait.status = RunWaitStatus::Claimed;
        wait.claimed_at = Some(now);
        wait.claimed_by = Some(worker.to_owned());
        Ok(Some(wait.clone()))
    }

    async fn finish_run_wait(
        &self,
        id: Uuid,
        resumed_run_id: Option<RunId>,
        _now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
        let Some(wait) = waits
            .iter_mut()
            .find(|wait| wait.id == id && wait.status == RunWaitStatus::Claimed)
        else {
            return Ok(false);
        };
        wait.status = RunWaitStatus::Done;
        wait.resumed_run_id = resumed_run_id;
        Ok(true)
    }

    async fn release_run_wait(
        &self,
        id: Uuid,
        available_at: DateTime<Utc>,
        _now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut waits = self.run_waits.lock().expect("等待表锁未被毒化");
        let Some(wait) = waits
            .iter_mut()
            .find(|wait| wait.id == id && wait.status == RunWaitStatus::Claimed)
        else {
            return Ok(false);
        };
        wait.status = if wait.outcome.is_some() {
            RunWaitStatus::Ready
        } else {
            RunWaitStatus::Waiting
        };
        wait.available_at = available_at;
        wait.claimed_at = None;
        wait.claimed_by = None;
        Ok(true)
    }

    async fn run_wait_for_parent_run(
        &self,
        parent_run_id: RunId,
    ) -> Result<Option<RunWait>, StoreError> {
        Ok(self
            .run_waits
            .lock()
            .expect("等待表锁未被毒化")
            .iter()
            .find(|wait| wait.parent_run_id == parent_run_id)
            .cloned())
    }

    async fn run_status(&self, run_id: RunId) -> Result<Option<TurnStatus>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.values().find_map(|entry| {
            entry
                .turns
                .iter()
                .find(|turn| turn.run_id == run_id)
                .map(|turn| turn.status)
        }))
    }
    async fn set_settings(
        &self,
        thread_id: ThreadId,
        settings: roostbot_protocol::item::ThreadSettings,
    ) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        if let Some(thread) = entry.thread.as_mut() {
            thread.settings = settings;
        }
        Ok(())
    }

    async fn set_skills_hash(&self, thread_id: ThreadId, hash: &str) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let thread = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| entry.thread.as_mut())
            .ok_or(StoreError::NotFound(thread_id))?;
        // 只改这一个字段：模型等其它设置原样保留。
        thread.settings.skills_hash = Some(hash.to_owned());
        Ok(())
    }

    async fn add_skills_loaded(
        &self,
        thread_id: ThreadId,
        names: &[String],
    ) -> Result<(), StoreError> {
        if names.is_empty() {
            return Ok(());
        }
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let thread = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| entry.thread.as_mut())
            .ok_or(StoreError::NotFound(thread_id))?;
        // 只合并 `skills_loaded`：与 PG 的 JSONB 合并同一语义（并集 + 去重），
        // 大小写不敏感地判重，避免 "review" / "Review" 各记一条。
        for name in names {
            let duplicate = thread
                .settings
                .skills_loaded
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(name));
            if !duplicate {
                thread.settings.skills_loaded.push(name.clone());
            }
        }
        Ok(())
    }

    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        Ok(self
            .threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| entry.owner.clone()))
    }

    async fn stamp_bot(
        &self,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let Some(entry) = threads.get_mut(&thread_id) else {
            return Ok(false);
        };
        if entry.deleted_at.is_some() {
            return Ok(false);
        }
        let mut thread = entry.thread.take().unwrap_or_else(|| Thread {
            id: thread_id,
            workspace_id: roostbot_core::WorkspaceId::default(),
            title: None,
            parent_thread_id: None,
            bot_id: None,
            settings: roostbot_protocol::item::ThreadSettings::default(),
            updated_at: String::new(),
        });
        // 与 SQL 的 `where bot_id is null` 一一对应：已经带身份的线程不再写。
        if thread.bot_id.is_some() && !force {
            entry.thread = Some(thread);
            return Ok(false);
        }
        thread.bot_id = Some(roostbot_core::BotId::from_uuid(bot_id));
        entry.thread = Some(thread);
        entry.stamps += 1;
        Ok(true)
    }

    async fn detach_parent(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let Some(entry) = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
        else {
            return Ok(false);
        };
        let Some(thread) = entry.thread.as_mut() else {
            return Ok(false);
        };
        if thread.parent_thread_id.take().is_none() {
            return Ok(false);
        }
        entry.updated_at = now();
        thread.updated_at.clone_from(&entry.updated_at);
        Ok(true)
    }

    async fn deleted(&self, thread_id: ThreadId) -> Result<bool, StoreError> {
        Ok(self
            .threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .is_some_and(|entry| entry.deleted_at.is_some()))
    }

    async fn list_page(
        &self,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let mut rows: Vec<ThreadSummary> = threads
            .values()
            .filter(|entry| entry.deleted_at.is_none())
            .filter(|entry| entry.owner.as_deref() == Some(user_id))
            .filter(|entry| entry.archived == archived)
            .filter(|entry| {
                workspace_id.is_none_or(|workspace| {
                    entry
                        .thread
                        .as_ref()
                        .is_some_and(|thread| thread.workspace_id.as_uuid() == workspace)
                })
            })
            .filter_map(|entry| {
                entry.thread.clone().map(|thread| ThreadSummary {
                    thread,
                    archived: entry.archived,
                    pinned: entry.pinned,
                })
            })
            .collect();
        // `updated_at desc, id desc`，与 PG 的排序键一致。
        rows.sort_by(|left, right| {
            right
                .thread
                .updated_at
                .cmp(&left.thread.updated_at)
                .then_with(|| right.thread.id.to_string().cmp(&left.thread.id.to_string()))
        });
        if let Some(cursor) = cursor {
            rows.retain(|row| {
                (
                    row.thread.updated_at.as_str(),
                    row.thread.id.to_string().as_str(),
                ) < (cursor.updated_at.as_str(), cursor.id.to_string().as_str())
            });
        }
        rows.truncate(limit);
        Ok(rows)
    }

    async fn update_thread(
        &self,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<ThreadSummary, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        if let Some(title) = title
            && let Some(thread) = entry.thread.as_mut()
        {
            thread.title = title;
        }
        if let Some(archived) = archived {
            entry.archived = archived;
        }
        if let Some(pinned) = pinned {
            entry.pinned = pinned;
        }
        entry.updated_at = now();
        if let Some(thread) = entry.thread.as_mut() {
            thread.updated_at.clone_from(&entry.updated_at);
        }
        let thread = entry
            .thread
            .clone()
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(ThreadSummary {
            thread,
            archived: entry.archived,
            pinned: entry.pinned,
        })
    }

    async fn soft_delete(&self, thread_id: ThreadId) -> Result<DeleteOutcome, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let Some(entry) = threads.get_mut(&thread_id) else {
            return Ok(DeleteOutcome::NotFound);
        };
        if entry.deleted_at.is_some() {
            return Ok(DeleteOutcome::NotFound);
        }
        if entry.running.is_some() {
            return Ok(DeleteOutcome::Busy);
        }
        entry.deleted_at = Some(now());
        Ok(DeleteOutcome::Deleted)
    }

    async fn run_for_turn(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<TurnRun>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.get(&thread_id).and_then(|entry| {
            entry
                .turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .map(|turn| TurnRun {
                    run_id: turn.run_id,
                    status: turn.status,
                })
        }))
    }

    async fn running_run(&self, thread_id: ThreadId) -> Result<Option<RunId>, StoreError> {
        Ok(self
            .threads
            .lock()
            .expect("线程存储锁未被毒化")
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| entry.running))
    }

    async fn run_thread(&self, run_id: RunId) -> Result<Option<ThreadId>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.iter().find_map(|(thread_id, entry)| {
            entry
                .runs
                .iter()
                .any(|run| run.run_id == run_id)
                .then_some(*thread_id)
        }))
    }

    async fn workspace_has_running_run(
        &self,
        workspace_id: roostbot_core::WorkspaceId,
    ) -> Result<bool, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads.values().any(|entry| {
            entry.deleted_at.is_none()
                && entry.running.is_some()
                && entry
                    .thread
                    .as_ref()
                    .is_some_and(|thread| thread.workspace_id == workspace_id)
        }))
    }

    async fn stats(&self, thread_id: ThreadId) -> Result<ThreadStats, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        Ok(ThreadStats {
            item_count: u64::try_from(entry.items.len()).unwrap_or(u64::MAX),
            last_activity_at: Some(entry.updated_at.clone()).filter(|value| !value.is_empty()),
        })
    }

    async fn fork_thread(
        &self,
        source_thread_id: ThreadId,
        from_item: ItemId,
        new_thread_id: ThreadId,
    ) -> Result<ForkOutcome, StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        // 先把源线程读成一个独立快照，再插入新线程：同一把锁覆盖"检查 running →
        // 复制"，与 PG 的 `select … for update` 同义。
        let (owner, source_thread, items, from_seq) = {
            let entry = threads
                .get(&source_thread_id)
                .filter(|entry| entry.deleted_at.is_none())
                .ok_or(StoreError::NotFound(source_thread_id))?;
            if entry.running.is_some() {
                return Ok(ForkOutcome::Busy);
            }
            let source_thread = entry
                .thread
                .clone()
                .ok_or(StoreError::NotFound(source_thread_id))?;
            let Some(from_seq) = entry
                .items
                .iter()
                .find(|item| item.id == from_item)
                .and_then(|item| item.seq)
            else {
                return Ok(ForkOutcome::ItemNotFound);
            };
            let items: Vec<Item> = entry
                .items
                .iter()
                .filter(|item| item.seq.is_some_and(|seq| seq <= from_seq))
                .cloned()
                .collect();
            (entry.owner.clone(), source_thread, items, from_seq)
        };

        if threads.contains_key(&new_thread_id) {
            return Err(StoreError::Conflict(format!(
                "分叉目标线程已存在: {new_thread_id}"
            )));
        }

        let updated_at = now();
        let mut thread = Thread {
            id: new_thread_id,
            updated_at: updated_at.clone(),
            ..source_thread
        };
        // 复制的 items 只到 `from_item`：源线程的 `skills_hash` 可能指向新历史中
        // 不存在的会话 system。清掉它，下一回合由"最后一条 system 正文"重新判断
        // 是否需要追加（`model` 等其它设置原样保留）。
        thread.settings.skills_hash = None;
        let item_count = u64::try_from(items.len()).unwrap_or(u64::MAX);
        threads.insert(
            new_thread_id,
            MemoryThread {
                thread: Some(thread.clone()),
                owner,
                items,
                next_seq: from_seq,
                updated_at,
                ..MemoryThread::default()
            },
        );
        Ok(ForkOutcome::Forked {
            thread: Box::new(thread),
            from_seq,
            item_count,
        })
    }

    async fn rewind_thread(
        &self,
        thread_id: ThreadId,
        to_item: ItemId,
    ) -> Result<RewindOutcome, StoreError> {
        let (owner, to_seq, removed_items) = {
            let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
            let entry = threads
                .get_mut(&thread_id)
                .filter(|entry| entry.deleted_at.is_none())
                .ok_or(StoreError::NotFound(thread_id))?;
            if entry.running.is_some() {
                return Ok(RewindOutcome::Busy);
            }
            let Some(to_seq) = entry
                .items
                .iter()
                .find(|item| item.id == to_item)
                .and_then(|item| item.seq)
            else {
                return Ok(RewindOutcome::ItemNotFound);
            };

            let before = entry.items.len();
            entry
                .items
                .retain(|item| item.seq.is_some_and(|seq| seq <= to_seq));
            let removed_items =
                u64::try_from(before.saturating_sub(entry.items.len())).unwrap_or(u64::MAX);
            entry.next_seq = to_seq;
            entry.updated_at = now();
            // 截断可能删掉最后一条会话 system：清掉 `skills_hash`，下一回合按
            // 剩下的"最后一条 system 正文"重新判断是否需要追加（`model` 等
            // 其它设置原样保留）。与 PG `rewind` 的 `settings - 'skills_hash'` 同义。
            if let Some(thread) = entry.thread.as_mut() {
                thread.settings.skills_hash = None;
            }

            // 已经被截掉的 turn 不能再通过 `latest_run` 暴露给 retry：
            // 与 PG 的 `update runs … turn_id = null` 同义（run 行保留）。
            let remaining_turns: std::collections::HashSet<TurnId> =
                entry.items.iter().map(|item| item.turn_id).collect();
            for run in &mut entry.runs {
                if run
                    .turn_id
                    .is_some_and(|turn_id| !remaining_turns.contains(&turn_id))
                {
                    run.turn_id = None;
                }
            }

            // 内存实现的历史投影里也保留 turns：截掉的 turn 不应再出现在
            // `StoredThread.turns`（PG 本来就不返回 turns）。
            entry
                .turns
                .retain(|turn| remaining_turns.contains(&turn.id));

            (
                entry.owner.clone().unwrap_or_default(),
                to_seq,
                removed_items,
            )
        };

        self.rewinds
            .lock()
            .expect("rewind 审计锁未被毒化")
            .push(MemoryRewind {
                thread_id,
                user_id: owner,
                to_item_id: to_item,
                to_seq,
                removed_items,
            });
        Ok(RewindOutcome::Rewound {
            to_seq,
            removed_items,
        })
    }
}

#[cfg(test)]
mod seq_tests {
    use super::*;
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::{ItemKind, ItemStatus, Thread, TurnStatus};

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::now(),
            title: None,
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: "2026-11-26T00:00:00Z".to_owned(),
        }
    }

    async fn store_with_thread() -> (MemoryThreadStore, ThreadId, RunId, TurnId) {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        store.create(thread(thread_id), "u1").await.unwrap();
        store.begin_run(thread_id, run_id).await.unwrap();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(roostbot_protocol::Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .unwrap();
        (store, thread_id, run_id, turn_id)
    }

    fn message(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: roostbot_core::ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq: None,
            kind: ItemKind::UserMessage {
                text: text.to_owned(),
                images: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn seq_is_gapless_and_stable_across_upsert() {
        let (store, thread_id, run_id, turn_id) = store_with_thread().await;

        let first = message(turn_id, "一");
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: first.clone(),
                },
            )
            .await
            .unwrap();
        let second = message(turn_id, "二");
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: second,
                },
            )
            .await
            .unwrap();

        let stored = store.load(thread_id).await.unwrap();
        assert_eq!(
            stored.items.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![Some(1), Some(2)],
            "seq 必须从 1 开始、无空洞"
        );

        // 更新第一条：seq 不变，不会消耗新序号
        let mut updated = first;
        if let ItemKind::UserMessage { text, .. } = &mut updated.kind {
            text.push_str("（改）");
        }
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: updated,
                },
            )
            .await
            .unwrap();
        let stored = store.load(thread_id).await.unwrap();
        assert_eq!(stored.items.len(), 2);
        assert_eq!(stored.items[0].seq, Some(1), "upsert 不该消耗新序号");
    }

    #[tokio::test]
    async fn second_run_on_same_thread_conflicts() {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        store.create(thread(thread_id), "u1").await.unwrap();
        store.begin_run(thread_id, RunId::now()).await.unwrap();

        let err = store.begin_run(thread_id, RunId::now()).await.unwrap_err();
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "同线程第二个回合应冲突"
        );

        // 回合结束后可以再抢
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id: RunId::now(),
                    turn_id: TurnId::now(),
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .unwrap();
        assert!(store.begin_run(thread_id, RunId::now()).await.is_ok());
    }

    /// issue #92：`add_skills_loaded` 是**合并**写——只动 `skills_loaded`，
    /// 其它设置原样保留；重复读去重（大小写不敏感）。
    #[tokio::test]
    async fn add_skills_loaded_merges_and_keeps_other_settings() {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        let settings = ThreadSettings {
            model: Some("m1".to_owned()),
            skills_hash: Some("sha256:abc".to_owned()),
            subagents_allowed: Some(true),
            ..ThreadSettings::default()
        };
        store
            .create(
                Thread {
                    settings,
                    ..thread(thread_id)
                },
                "u1",
            )
            .await
            .unwrap();

        store
            .add_skills_loaded(thread_id, &["Market-Watch".to_owned()])
            .await
            .unwrap();
        // 同一个技能换大小写再读一次：不重复记录；新技能追加。
        store
            .add_skills_loaded(thread_id, &["market-watch".to_owned(), "review".to_owned()])
            .await
            .unwrap();
        // 空列表 = 无操作。
        store.add_skills_loaded(thread_id, &[]).await.unwrap();

        let stored = store.load(thread_id).await.unwrap().thread.unwrap();
        assert_eq!(
            stored.settings.skills_loaded,
            vec!["Market-Watch".to_owned(), "review".to_owned()],
            "重复读去重、首次记录的写法保留"
        );
        assert_eq!(stored.settings.model.as_deref(), Some("m1"));
        assert_eq!(stored.settings.skills_hash.as_deref(), Some("sha256:abc"));
        assert_eq!(stored.settings.subagents_allowed, Some(true));

        // 线程不存在：非空写入返回 NotFound（调用方只记日志）。
        let err = store
            .add_skills_loaded(ThreadId::now(), &["review".to_owned()])
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::NotFound(_)));
    }
}

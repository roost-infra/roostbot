//! 线程存储的内存实现：契约测试与本地无数据库模式用。
//!
//! 语义与 Postgres 实现保持一致：
//! - `create` 幂等；
//! - `ItemUpserted` 按 `(thread_id, item_id)` 原地替换，**不改变 seq**
//!   （对应数据库里 seq 只在首次插入时分配）；
//! - `TurnFinished` 只改状态；
//! - `begin_run` 用每线程的"在跑集合"挡并发，对应数据库的部分唯一索引。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::{Item, Thread, Turn};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use roostbot_protocol::ItemKind;

use super::tail_window;
use super::{
    DeleteOutcome, PageCursor, StoredPage, ThreadCursor, ThreadEvent, ThreadStats, ThreadStore,
    ThreadSummary, TurnRun,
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
    /// 可选：整个线程快照写入 SQLite。`None` = 纯内存（测试/演示）。
    sqlite: Option<Mutex<Connection>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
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
    /// 已归档（对应 PG 的 `archived_at is not null`）。
    archived: bool,
    /// 软删时间；非空 = 不可见。
    deleted_at: Option<String>,
    /// 最后活动时间（对应 PG 的 `threads.updated_at`）。
    updated_at: String,
    /// `stamp_bot` 真正写到的次数（测试用：`Once` 的第二次不该再写）。
    stamps: usize,
}

fn parse_thread_id(raw: &str) -> Result<ThreadId, StoreError> {
    Uuid::parse_str(raw)
        .map(ThreadId::from_uuid)
        .map_err(|err| StoreError::Unavailable(format!("thread id {raw}: {err}")))
}

fn parse_run_id(raw: &str) -> Result<RunId, StoreError> {
    Uuid::parse_str(raw)
        .map(RunId::from_uuid)
        .map_err(|err| StoreError::Unavailable(format!("run id {raw}: {err}")))
}

impl MemoryThreadStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 打开（或创建）SQLite 线程库，并把全部线程恢复进内存。
    ///
    /// 表结构是 normalized 的：线程元数据、turns、items 分表存；内存逻辑仍是
    /// 单一实现，写操作成功后只 upsert 当前线程，避免全量快照互相覆盖。
    pub fn with_sqlite(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn =
            Connection::open(path).map_err(|err| StoreError::Unavailable(err.to_string()))?;
        conn.execute_batch(
            "create table if not exists threads (
                 id text primary key,
                 owner text,
                 thread_json text,
                 updated_at text not null,
                 next_seq integer not null,
                 running text,
                 archived integer not null,
                 deleted_at text,
                 stamps integer not null
             );
             create table if not exists turns (
                 thread_id text not null,
                 turn_id text not null,
                 data_json text not null,
                 primary key (thread_id, turn_id)
             );
             create table if not exists items (
                 thread_id text not null,
                 item_id text not null,
                 seq integer not null,
                 data_json text not null,
                 primary key (thread_id, item_id)
             );
             create index if not exists items_thread_seq on items(thread_id, seq);",
        )
        .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        let mut threads = HashMap::new();
        let mut stmt = conn
            .prepare("select id, owner, thread_json, updated_at, next_seq, running, archived, deleted_at, stamps from threads")
            .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            })
            .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        for row in rows {
            let (
                id,
                owner,
                thread_json,
                updated_at,
                next_seq,
                running,
                archived,
                deleted_at,
                stamps,
            ) = row.map_err(|err| StoreError::Unavailable(err.to_string()))?;
            let thread_id = parse_thread_id(&id)?;
            let mut entry = MemoryThread {
                owner,
                thread: thread_json
                    .map(|json| serde_json::from_str(&json))
                    .transpose()
                    .map_err(|err| StoreError::Unavailable(format!("thread json: {err}")))?,
                updated_at,
                next_seq: next_seq.max(0).cast_unsigned(),
                running: running.as_deref().map(parse_run_id).transpose()?,
                archived: archived != 0,
                deleted_at,
                stamps: usize::try_from(stamps.max(0)).unwrap_or(usize::MAX),
                ..MemoryThread::default()
            };
            let mut stmt = conn
                .prepare("select data_json from turns where thread_id = ?1 order by turn_id")
                .map_err(|err| StoreError::Unavailable(err.to_string()))?;
            entry.turns = stmt
                .query_map(params![thread_id.to_string()], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|err| StoreError::Unavailable(err.to_string()))?
                .map(|json| {
                    let json = json.map_err(|err| StoreError::Unavailable(err.to_string()))?;
                    serde_json::from_str(&json)
                        .map_err(|err| StoreError::Unavailable(format!("turn json: {err}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut stmt = conn
                .prepare("select data_json from items where thread_id = ?1 order by seq")
                .map_err(|err| StoreError::Unavailable(err.to_string()))?;
            entry.items = stmt
                .query_map(params![thread_id.to_string()], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(|err| StoreError::Unavailable(err.to_string()))?
                .map(|json| {
                    let json = json.map_err(|err| StoreError::Unavailable(err.to_string()))?;
                    serde_json::from_str(&json)
                        .map_err(|err| StoreError::Unavailable(format!("item json: {err}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            threads.insert(thread_id, entry);
        }
        drop(stmt);
        Ok(Self {
            threads: Mutex::new(threads),
            sqlite: Some(Mutex::new(conn)),
        })
    }

    fn persist_thread(&self, thread_id: ThreadId, entry: &MemoryThread) -> Result<(), StoreError> {
        let Some(db) = &self.sqlite else {
            return Ok(());
        };
        let thread_json = entry
            .thread
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|err| StoreError::Unavailable(format!("serialize thread: {err}")))?;
        let mut conn = db.lock().expect("sqlite 锁未被毒化");
        let tx = conn
            .transaction()
            .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        tx.execute(
            "insert into threads (id, owner, thread_json, updated_at, next_seq, running, archived, deleted_at, stamps)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             on conflict(id) do update set
               owner = excluded.owner,
               thread_json = excluded.thread_json,
               updated_at = excluded.updated_at,
               next_seq = excluded.next_seq,
               running = excluded.running,
               archived = excluded.archived,
               deleted_at = excluded.deleted_at,
               stamps = excluded.stamps",
            params![
                thread_id.to_string(),
                entry.owner,
                thread_json,
                entry.updated_at,
                entry.next_seq.cast_signed(),
                entry.running.map(|run| run.to_string()),
                i64::from(entry.archived),
                entry.deleted_at,
                i64::try_from(entry.stamps).unwrap_or(i64::MAX),
            ],
        )
        .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        tx.execute(
            "delete from turns where thread_id = ?1",
            params![thread_id.to_string()],
        )
        .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        for turn in &entry.turns {
            let json = serde_json::to_string(turn)
                .map_err(|err| StoreError::Unavailable(format!("serialize turn: {err}")))?;
            tx.execute(
                "insert into turns (thread_id, turn_id, data_json) values (?1, ?2, ?3)",
                params![thread_id.to_string(), turn.id.to_string(), json],
            )
            .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        }
        tx.execute(
            "delete from items where thread_id = ?1",
            params![thread_id.to_string()],
        )
        .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        for item in &entry.items {
            let json = serde_json::to_string(item)
                .map_err(|err| StoreError::Unavailable(format!("serialize item: {err}")))?;
            tx.execute(
                "insert into items (thread_id, item_id, seq, data_json) values (?1, ?2, ?3, ?4)",
                params![
                    thread_id.to_string(),
                    item.id.to_string(),
                    item.seq.unwrap_or(0).cast_signed(),
                    json
                ],
            )
            .map_err(|err| StoreError::Unavailable(err.to_string()))?;
        }
        tx.commit()
            .map_err(|err| StoreError::Unavailable(err.to_string()))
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
        let thread_id = thread.id;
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
        self.persist_thread(thread_id, entry)?;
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
            items,
            next_cursor,
            prev_cursor,
        })
    }

    async fn last_system_message(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        Ok(threads
            .get(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .and_then(|entry| {
                entry.items.iter().rev().find_map(|item| match &item.kind {
                    ItemKind::SystemMessage { text } => Some(text.clone()),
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
                turn_id, status, ..
            } => {
                if let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == turn_id) {
                    turn.status = status;
                }
                entry.running = None;
            }
        }
        self.persist_thread(thread_id, entry)?;
        Ok(())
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
        self.persist_thread(thread_id, entry)?;
        Ok(())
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
        self.persist_thread(thread_id, entry)?;
        Ok(())
    }

    async fn set_skills_hash(&self, thread_id: ThreadId, hash: &str) -> Result<(), StoreError> {
        let mut threads = self.threads.lock().expect("线程存储锁未被毒化");
        let entry = threads
            .get_mut(&thread_id)
            .filter(|entry| entry.deleted_at.is_none())
            .ok_or(StoreError::NotFound(thread_id))?;
        // 只改这一个字段：模型等其它设置原样保留。
        entry
            .thread
            .as_mut()
            .ok_or(StoreError::NotFound(thread_id))?
            .settings
            .skills_hash = Some(hash.to_owned());
        self.persist_thread(thread_id, entry)?;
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
        self.persist_thread(thread_id, entry)?;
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
        self.persist_thread(thread_id, entry)?;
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
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let threads = self.threads.lock().expect("线程存储锁未被毒化");
        let mut rows: Vec<ThreadSummary> = threads
            .values()
            .filter(|entry| entry.deleted_at.is_none())
            .filter(|entry| entry.owner.as_deref() == Some(user_id))
            .filter(|entry| entry.archived == archived)
            .filter_map(|entry| {
                entry.thread.clone().map(|thread| ThreadSummary {
                    thread,
                    archived: entry.archived,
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
        entry.updated_at = now();
        if let Some(thread) = entry.thread.as_mut() {
            thread.updated_at.clone_from(&entry.updated_at);
        }
        let thread = entry
            .thread
            .clone()
            .ok_or(StoreError::NotFound(thread_id))?;
        let archived = entry.archived;
        self.persist_thread(thread_id, entry)?;
        Ok(ThreadSummary { thread, archived })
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
        self.persist_thread(thread_id, entry)?;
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
}

#[cfg(test)]
mod sqlite_tests {
    use super::*;
    use crate::thread::{ThreadEvent, ThreadStore};
    use roostbot_protocol::item::ItemStatus;
    use roostbot_protocol::{Item, ItemKind, Thread, ThreadSettings};

    fn db_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("roostbot-sqlite-{}.sqlite", Uuid::now_v7()))
    }

    fn thread() -> Thread {
        Thread {
            id: ThreadId::now(),
            workspace_id: roostbot_core::WorkspaceId::now(),
            title: Some("sqlite".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn thread_survives_reopen() {
        let path = db_path();
        let thread = thread();
        let thread_id = thread.id;
        let turn_id = TurnId::now();
        let run_id = RunId::now();
        {
            let store = MemoryThreadStore::with_sqlite(&path).expect("open");
            store.create(thread, "user").await.unwrap();
            store
                .append(
                    thread_id,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: Item {
                            id: roostbot_core::ItemId::now(),
                            seq: None,
                            turn_id,
                            status: ItemStatus::Completed,
                            kind: ItemKind::AgentMessage {
                                text: "hello".to_owned(),
                            },
                        },
                    },
                )
                .await
                .unwrap();
        }
        {
            let reopened = MemoryThreadStore::with_sqlite(&path).expect("reopen");
            let stored = reopened.load(thread_id).await.unwrap();
            assert_eq!(stored.thread.unwrap().title.as_deref(), Some("sqlite"));
            assert_eq!(stored.items.len(), 1);
            assert_eq!(stored.items[0].seq, Some(1));
        }
        let _ = std::fs::remove_file(path);
    }
}

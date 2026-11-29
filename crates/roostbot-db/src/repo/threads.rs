//! 线程仓储。
//!
//! 并发原语：主键上的 `insert … on conflict (id) do update`。POST 消息时
//! "线程不存在则创建" 靠它一次往返完成，不需要先查再插（会有竞态）。
//!
//! `parent_thread_id` 是子代理的父子关系（ADR 0006：子代理就是另一个 thread，
//! 一列就够），由迁移 `0014_share_links.sql` 加上；子代理的只读查询只读这一列。
//!
//! 生命周期（批次 3.5，迁移 `0019_thread_lifecycle.sql`）：
//! - `archived_at` 非空 = 已归档；`GET /threads` 默认只列未归档；
//! - `deleted_at` 非空 = 软删；**所有读路径都加 `deleted_at is null`**，
//!   删除本身是一条 update，历史行保留；
//! - 列表游标是 `(updated_at, id)`：同毫秒的线程靠 id 兜底，不依赖 offset。

use roostbot_core::ThreadId;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// fork 的源线程元数据（`for update` 锁住的那一行）。
#[derive(Debug, Clone, FromRow)]
pub struct ForkSourceRow {
    pub user_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<Uuid>,
    pub parent_thread_id: Option<Uuid>,
    pub bot_id: Option<Uuid>,
    pub settings: serde_json::Value,
}

/// [`ThreadRepo::fork`] 的结果。
///
/// `Forked` 直接携带 `insert … returning` 出来的行：新线程在事务内就构造好了
/// 返回值，提交后不再查库。否则"提交成功、随后的读失败"会让调用方以为分叉没
/// 发生（分叉实际已落库，换新 id 重试还会再建一条线程）。
#[derive(Debug, Clone)]
pub enum ForkResult {
    Forked {
        /// `insert … returning` 的新线程行（同事务、提交前的快照）。
        thread: Box<ThreadRow>,
        from_seq: i64,
        item_count: i64,
    },
    /// 源线程仍有 running 的 run。
    Busy,
    /// `from_item` 不在源线程里。
    ItemNotFound,
    /// 源线程不存在 / 已软删。
    ThreadNotFound,
}

/// [`ThreadRepo::rewind`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindResult {
    Rewound {
        to_seq: i64,
        removed_items: i64,
    },
    /// 线程仍有 running 的 run。
    Busy,
    /// `to_item` 不在线程里。
    ItemNotFound,
    /// 线程不存在 / 已软删。
    ThreadNotFound,
}

const THREAD_COLUMNS: &str = "id, user_id, title, workspace_id, parent_thread_id, bot_id, settings, \
     pinned, archived_at::text as archived_at, deleted_at::text as deleted_at, \
     updated_at::text as updated_at";

#[derive(Debug, Clone, FromRow)]
pub struct ThreadRow {
    pub id: Uuid,
    pub user_id: String,
    pub title: Option<String>,
    pub workspace_id: Option<Uuid>,
    /// 非空 = 这是某个父线程的子代理线程。
    pub parent_thread_id: Option<Uuid>,
    /// 非空 = 这条线程属于哪个 bot 身份（批次 6b，见迁移 `0021_bot_identity.sql`）。
    pub bot_id: Option<Uuid>,
    pub settings: serde_json::Value,
    /// 置顶（issue #30，迁移 `0044_thread_tuning.sql`）。列表按它排在最前。
    pub pinned: bool,
    /// 非空 = 已归档。
    pub archived_at: Option<String>,
    /// 非空 = 已软删（历史行仍保留）。
    pub deleted_at: Option<String>,
    /// RFC 3339（SQL 里 `updated_at::text`）。
    pub updated_at: String,
}

/// 线程列表游标：上一页最后一条的 `(updated_at, id)`。
///
/// PG 只用 `id` 回查该行的 `updated_at`（避免解析时间字符串），
/// 内存实现两者都用；两条路径的排序键一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCursor {
    pub updated_at: String,
    pub id: Uuid,
}

#[derive(Debug, Clone, Default)]
pub struct ThreadRepo;

impl ThreadRepo {
    /// 幂等创建：已存在时只刷新 `updated_at`，不改 owner。
    ///
    /// `parent_thread_id` / `bot_id` 只在首次插入时写入（父线程与身份对已有线程不可变）；
    /// 已存在的行不动它，与 `workspace_id` 的 `coalesce` 语义一致——重复 create 不能把
    /// 子代理"升格"成根线程，也不能把一条已有身份的线程换到别的 bot 上。
    /// 已软删的行**不复活**：`deleted_at` 保持不变，上层据此回 404。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        user_id: &str,
        title: Option<&str>,
        workspace_id: Option<Uuid>,
        parent_thread_id: Option<Uuid>,
        bot_id: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into threads (id, user_id, title, workspace_id, parent_thread_id, bot_id) \
             values ($1, $2, $3, $4, $5, $6) \
             on conflict (id) do update set updated_at = now(), \
                 workspace_id = coalesce(threads.workspace_id, excluded.workspace_id), \
                 bot_id = coalesce(threads.bot_id, excluded.bot_id)",
        )
        .bind(thread_id.as_uuid())
        .bind(user_id)
        .bind(title)
        .bind(workspace_id)
        .bind(parent_thread_id)
        .bind(bot_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 给线程盖一次 bot 身份。返回是否真的改到了行。
    ///
    /// `force = false`（默认语义）：`where bot_id is null`——已经带身份的线程不再写，
    /// 这就是"legacy 线程首次使用时盖一次"。`force = true`：线程原来的 bot 已删或
    /// 不属于这个用户，改绑到地方的默认（resolver 的 rebind 分支）。
    ///
    /// **不动 `updated_at`**：这是归属元数据，不是一次读写；
    /// 让它参与排序会把"首次发消息"变成线程列表里的一次跳动。
    pub async fn stamp_bot(
        pool: &PgPool,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, sqlx::Error> {
        let rows = if force {
            sqlx::query("update threads set bot_id = $2 where id = $1")
                .bind(thread_id.as_uuid())
                .bind(bot_id)
                .execute(pool)
                .await?
                .rows_affected()
        } else {
            sqlx::query("update threads set bot_id = $2 where id = $1 and bot_id is null")
                .bind(thread_id.as_uuid())
                .bind(bot_id)
                .execute(pool)
                .await?
                .rows_affected()
        };
        Ok(rows > 0)
    }

    /// 解除子代理的父子关联（`DELETE /subagents/{name}`）：只清 `parent_thread_id`。
    ///
    /// 线程本身保留（历史是事实）；返回是否真的改到了行。
    pub async fn detach_parent(pool: &PgPool, thread_id: Uuid) -> Result<bool, sqlx::Error> {
        let rows = sqlx::query(
            "update threads set parent_thread_id = null, updated_at = now() \
             where id = $1 and parent_thread_id is not null and deleted_at is null",
        )
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(rows > 0)
    }

    pub async fn get(pool: &PgPool, thread_id: ThreadId) -> Result<Option<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads where id = $1 and deleted_at is null"
        ))
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 行存在且已软删。给「已删线程不能再起回合」用：`get` 对两种不存在都返回 `None`，
    /// 不能据此把「已删」误判成「首次创建」。
    pub async fn is_deleted(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let (deleted,): (bool,) = sqlx::query_as(
            "select exists(select 1 from threads where id = $1 and deleted_at is not null)",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(pool)
        .await?;
        Ok(deleted)
    }

    pub async fn list(pool: &PgPool, limit: usize) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads where deleted_at is null \
             order by updated_at desc limit $1"
        ))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 分页列表：只列该用户、未删、归档状态匹配的线程。
    ///
    /// 游标用 `(updated_at, id) < (cursor.updated_at, cursor.id)` 的行比较；
    /// `cursor.updated_at` 由子查询按 id 回查（客户端不该传时间串），
    /// 这样不用在 Rust 侧解析 PostgreSQL 的时间文本。
    pub async fn list_page(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<ThreadRow>, sqlx::Error> {
        let cursor_id = cursor.as_ref().map(|cursor| cursor.id);
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {columns} from threads t \
             where t.user_id = $1 and t.deleted_at is null \
               and (t.archived_at is not null) = $2 \
               and ($5::uuid is null or t.workspace_id = $5) \
               and ($3::uuid is null or (t.updated_at, t.id) < ( \
                     select c.updated_at, c.id from threads c \
                     where c.id = $3 and c.user_id = $1)) \
             order by t.updated_at desc, t.id desc limit $4",
            columns = THREAD_COLUMNS.replace(", ", ", t."),
        ))
        .bind(user_id)
        .bind(archived)
        .bind(cursor_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    /// 子代理线程：`parent_thread_id is not null`，且归属该用户（不跨用户泄露）。
    ///
    /// `parent` 为 `Some` 时只取该父线程的直接子代理。
    pub async fn list_children(
        pool: &PgPool,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, sqlx::Error> {
        sqlx::query_as::<_, ThreadRow>(&format!(
            "select {THREAD_COLUMNS} from threads \
             where user_id = $1 and parent_thread_id is not null and deleted_at is null \
               and ($2::uuid is null or parent_thread_id = $2) \
             order by updated_at desc limit $3"
        ))
        .bind(user_id)
        .bind(parent.map(|thread_id| thread_id.as_uuid()))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 改标题 / 归档 / 置顶。不存在的线程返回 `None`。
    ///
    /// `title` 的三态：`None` = 不改，`Some(None)` = 清空，`Some(Some(v))` = 写入。
    pub async fn update(
        pool: &PgPool,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<Option<ThreadRow>, sqlx::Error> {
        let (set_title, new_title) = match &title {
            Some(value) => (true, value.clone()),
            None => (false, None),
        };
        let affected = sqlx::query(
            "update threads set \
                 title = case when $2 then $3 else title end, \
                 archived_at = case when $4::boolean is null then archived_at \
                                    when $4 then now() else null end, \
                 pinned = coalesce($5::boolean, pinned), \
                 updated_at = now() \
             where id = $1 and deleted_at is null",
        )
        .bind(thread_id.as_uuid())
        .bind(set_title)
        .bind(new_title)
        .bind(archived)
        .bind(pinned)
        .execute(pool)
        .await?
        .rows_affected();
        if affected == 0 {
            return Ok(None);
        }
        Self::get(pool, thread_id).await
    }

    /// 软删。**同一条 SQL 里挡住在跑的回合**：先查再删会有竞态。
    ///
    /// 返回 `true` 表示本次删除生效；`false` 表示行不存在、已删，
    /// 或仍有 running 的 run——调用方再用 [`ThreadRepo::get`] / [`ThreadRepo::has_running`]
    /// 区分 404 与 409。
    pub async fn soft_delete(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update threads t set deleted_at = now(), updated_at = now() \
             where t.id = $1 and t.deleted_at is null \
               and not exists (select 1 from runs r \
                               where r.thread_id = t.id and r.status = 'running')",
        )
        .bind(thread_id.as_uuid())
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    pub async fn has_running(pool: &PgPool, thread_id: ThreadId) -> Result<bool, sqlx::Error> {
        let (running,): (bool,) = sqlx::query_as(
            "select exists(select 1 from runs where thread_id = $1 and status = 'running')",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(pool)
        .await?;
        Ok(running)
    }

    /// 在事务里锁住一条未删除的线程行（`select … for update`）。
    ///
    /// `begin_run` / fork / rewind 共用这把锁：起回合与截断/复制历史不能交错，
    /// 否则 fork 可能复制到半个回合，rewind 也可能把刚起跑的回合截掉。
    /// 返回 `false` = 线程不存在或已软删。
    pub async fn lock_live_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        thread_id: ThreadId,
    ) -> Result<bool, sqlx::Error> {
        let row: Option<(Uuid,)> = sqlx::query_as(
            "select id from threads where id = $1 and deleted_at is null for update",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.is_some())
    }

    /// 从 `from_item` 分叉：复制线程元数据与 `seq <= from_item.seq` 的 items。
    ///
    /// 三个条件在同一条事务里成立（锁顺序与 `begin_run` 一致）：
    /// 1. 源线程存在且未删；
    /// 2. 源线程没有 running run（park 中的父回合也是 running，一并挡住）；
    /// 3. `from_item` 属于源线程。
    ///
    /// items 的 `item_id` / `seq` / `payload` **原样复制**（PK 是
    /// `(thread_id, item_id)`，跨线程可复用），所以新线程到该点为止的历史与
    /// 源线程逐条一致；artifact / transcript 引用不会复制大文件。
    ///
    /// `threads` 的主键冲突（目标 id 已存在）以 `23505` 原样返回，由 store
    /// 翻成 `Conflict`。新线程行由事务内的 `insert … returning` 取出并随结果
    /// 返回，调用方不需要（也不应该）在提交后再读一次。
    pub async fn fork(
        pool: &PgPool,
        source_thread_id: ThreadId,
        from_item_id: Uuid,
        new_thread_id: ThreadId,
    ) -> Result<ForkResult, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let source = sqlx::query_as::<_, ForkSourceRow>(
            "select user_id, title, workspace_id, parent_thread_id, bot_id, settings \
             from threads where id = $1 and deleted_at is null for update",
        )
        .bind(source_thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(source) = source else {
            return Ok(ForkResult::ThreadNotFound);
        };

        let (busy,): (bool,) = sqlx::query_as(
            "select exists(select 1 from runs where thread_id = $1 and status = 'running')",
        )
        .bind(source_thread_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if busy {
            return Ok(ForkResult::Busy);
        }

        let from_seq: Option<(i64,)> =
            sqlx::query_as("select seq from items where thread_id = $1 and item_id = $2")
                .bind(source_thread_id.as_uuid())
                .bind(from_item_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((from_seq,)) = from_seq else {
            return Ok(ForkResult::ItemNotFound);
        };

        // 复制的 items 只到 `from_item`：设置里的 `skills_hash` 可能指向新历史中
        // 不存在的会话 system。清掉它，下一回合由"最后一条 system 正文"重新判断
        // 是否需要追加（`model` 等其它设置原样保留）。
        let mut settings = source.settings.clone();
        if let Some(object) = settings.as_object_mut() {
            object.remove("skills_hash");
        }

        // 返回新行而不是提交后再 `get`：分叉事务提交成功但随后读失败时，
        // 调用方会拿到错误却留下一条已分叉的线程（以新 id 重试会再建一条）。
        let thread = sqlx::query_as::<_, ThreadRow>(&format!(
            "insert into threads \
                 (id, user_id, title, workspace_id, parent_thread_id, bot_id, settings, next_seq) \
             values ($1, $2, $3, $4, $5, $6, $7, $8) \
             returning {THREAD_COLUMNS}"
        ))
        .bind(new_thread_id.as_uuid())
        .bind(&source.user_id)
        .bind(&source.title)
        .bind(source.workspace_id)
        .bind(source.parent_thread_id)
        .bind(source.bot_id)
        .bind(&settings)
        .bind(from_seq)
        .fetch_one(&mut *tx)
        .await?;

        // 复制引用，不复制任何工作区文件：payload 里的 path / artifact 仍指向
        // 同一个工作区，新线程按（同样的）workspace 权限读取。
        let copied = sqlx::query(
            "insert into items \
                 (thread_id, item_id, run_id, turn_id, seq, status, kind, payload, created_at, updated_at) \
             select $1, item_id, run_id, turn_id, seq, status, kind, payload, created_at, now() \
             from items where thread_id = $2 and seq <= $3",
        )
        .bind(new_thread_id.as_uuid())
        .bind(source_thread_id.as_uuid())
        .bind(from_seq)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(ForkResult::Forked {
            thread: Box::new(thread),
            from_seq,
            item_count: i64::try_from(copied.rows_affected()).unwrap_or(i64::MAX),
        })
    }

    /// 回溯：物理删除 `seq > to_item.seq` 的 items，并写一条审计。
    ///
    /// 同一个事务里做四件事：
    /// 1. 锁线程、挡 running run（与 `begin_run` 的锁互斥）；
    /// 2. 写 `thread_rewinds`（谁、截到哪条、删了多少）；
    /// 3. 删除尾部 items；
    /// 4. `next_seq` 退回收割点；把已经没有任何 item 的 run 的 `turn_id` 置空，
    ///    这样 `latest_run` 不会把已截掉的 turn 再暴露给 retry。
    ///
    /// run 行本身**不删**：fork 出来的线程可能仍引用源线程的 `run_id`
    /// （`items.run_id` 外键），删掉会破坏引用。`turn_id = null` 足够让
    /// retry 在 `retry_no_turn` 处拒绝。
    pub async fn rewind(
        pool: &PgPool,
        thread_id: ThreadId,
        to_item_id: Uuid,
    ) -> Result<RewindResult, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let owner: Option<(String,)> = sqlx::query_as(
            "select user_id from threads where id = $1 and deleted_at is null for update",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((user_id,)) = owner else {
            return Ok(RewindResult::ThreadNotFound);
        };

        let (busy,): (bool,) = sqlx::query_as(
            "select exists(select 1 from runs where thread_id = $1 and status = 'running')",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(&mut *tx)
        .await?;
        if busy {
            return Ok(RewindResult::Busy);
        }

        let to_seq: Option<(i64,)> =
            sqlx::query_as("select seq from items where thread_id = $1 and item_id = $2")
                .bind(thread_id.as_uuid())
                .bind(to_item_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((to_seq,)) = to_seq else {
            return Ok(RewindResult::ItemNotFound);
        };

        let removed = sqlx::query("delete from items where thread_id = $1 and seq > $2")
            .bind(thread_id.as_uuid())
            .bind(to_seq)
            .execute(&mut *tx)
            .await?;
        let removed_items = i64::try_from(removed.rows_affected()).unwrap_or(i64::MAX);

        sqlx::query(
            "insert into thread_rewinds \
                 (id, thread_id, user_id, to_item_id, to_seq, removed_items) \
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(thread_id.as_uuid())
        .bind(&user_id)
        .bind(to_item_id)
        .bind(to_seq)
        .bind(removed_items)
        .execute(&mut *tx)
        .await?;

        // `skills_hash` 记的是"最近一次写进历史的会话 system"；截断可能把那条
        // system 删掉，旧 hash 会让 `skills_append` 误判「没变化」而不再追加。
        // 清掉它，让下一回合按剩下的"最后一条 system 正文"重新判断（`model`
        // 等其它设置原样保留）。
        sqlx::query(
            "update threads \
             set next_seq = $2, updated_at = now(), settings = settings - 'skills_hash'::text \
             where id = $1",
        )
        .bind(thread_id.as_uuid())
        .bind(to_seq)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "update runs r set turn_id = null \
             where r.thread_id = $1 and r.turn_id is not null \
               and not exists (select 1 from items i \
                               where i.thread_id = $1 and i.turn_id = r.turn_id)",
        )
        .bind(thread_id.as_uuid())
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(RewindResult::Rewound {
            to_seq,
            removed_items,
        })
    }
}

//! item 历史仓储。
//!
//! 并发原语：主键 `(thread_id, item_id)` 上的 `insert … on conflict do update`。
//! 同一 item 的生命周期是 `started → completed/failed`，流式增量不落库，
//! 只落 item 的快照（`payload` 是完整 `ItemKind` 的 JSON）。
//!
//! `seq` 是**每线程无空洞**的序号：首次插入时从 `threads.next_seq` 分配，
//! 冲突更新不改 seq，所以 upsert 不会打乱线程内顺序。
//! 分配与插入在同一个事务里；同一线程同时只有一个 running 的 run，
//! 所以 `select … for update` 就够，不需要额外锁。

use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
struct ItemRow {
    item_id: Uuid,
    turn_id: Uuid,
    seq: i64,
    status: String,
    payload: serde_json::Value,
}

/// 分页查询行：比 [`ItemRow`] 多两个"相邻方向还有没有"的标志。
///
/// 标志由同一条 SQL 里的两个 `exists` 算出来（`items_thread_seq` 索引点查），
/// 调用方因此不需要再发一次"有没有下一页"的查询。
#[derive(Debug, Clone, FromRow)]
struct ItemPageRow {
    item_id: Uuid,
    turn_id: Uuid,
    seq: i64,
    status: String,
    payload: serde_json::Value,
    has_older: bool,
    has_newer: bool,
}

impl ItemPageRow {
    fn into_item(self) -> Result<Item, sqlx::Error> {
        row_to_item(ItemRow {
            item_id: self.item_id,
            turn_id: self.turn_id,
            seq: self.seq,
            status: self.status,
            payload: self.payload,
        })
    }
}

/// 分页游标：`after` / `before` 都是**线程内 `seq`**（不是偏移量），且排他。
///
/// - 两个都为 `None` → 最新一页；
/// - `before` → 更旧的一页（聊天界面向上加载历史）；
/// - `after` → 更新的一页（兼容旧的 `after` 语义）。
///
/// 两个同时给时 SQL 按区间交集处理；HTTP 层会拒绝这种请求（400）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemPageCursor {
    pub after: Option<u64>,
    pub before: Option<u64>,
}

/// SQL 侧的一页 item。
#[derive(Debug, Clone, Default)]
pub struct ItemPage {
    /// 按 `seq` **升序**；最多 `limit + 1` 行（多出的那条只用于判断方向）。
    pub items: Vec<Item>,
    /// 本页首条之前（更旧）是否还有行。
    pub has_older: bool,
    /// 本页末条之后（更新）是否还有行。
    pub has_newer: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ItemRepo;

impl ItemRepo {
    /// 取该线程下一个可用的 seq（调用方负责在事务内使用）。
    ///
    /// 走 `threads.next_seq` 的加锁更新：同一线程的写入天然串行，
    /// 也不会像全局序列那样跳号。
    pub async fn next_seq(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        thread_id: ThreadId,
    ) -> Result<i64, sqlx::Error> {
        let (seq,): (i64,) = sqlx::query_as(
            // 先自增再取新值：first seq = 1。
            // 内存实现也是 1 起（`entry.next_seq += 1`），两边必须一致，
            // 否则 `after=0` 在 PG 下会吞掉第一条 item。
            "update threads set next_seq = next_seq + 1, updated_at = now() \
             where id = $1 returning next_seq",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(&mut **tx)
        .await?;
        Ok(seq)
    }

    /// 按 `(thread_id, item_id)` upsert。`seq` 只在**首次插入**时分配，
    /// 更新不会消耗序号（否则会留下空洞）。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        run_id: RunId,
        item: &Item,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        Self::upsert_tx(&mut tx, thread_id, run_id, item).await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`Self::upsert`] 的事务内版本：`begin` / `commit` 由调用方负责。
    ///
    /// 单独拆出来，是为了让"改多张表但必须一起成立"的路径（崩溃恢复的清扫：
    /// 收口 `runs` + 写一条解释断了的原因的 item）共用一个事务——要么都成立，
    /// 要么都不成立，不会留下"行已 failed、历史里却没有解释"的半成品。
    pub async fn upsert_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        thread_id: ThreadId,
        run_id: RunId,
        item: &Item,
    ) -> Result<(), sqlx::Error> {
        let payload =
            serde_json::to_value(&item.kind).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;

        // 已存在 → 直接更新，不碰 next_seq。
        let updated = sqlx::query(
            "update items set status = $3, kind = $4, payload = $5, updated_at = now() \
             where thread_id = $1 and item_id = $2",
        )
        .bind(thread_id.as_uuid())
        .bind(item.id.as_uuid())
        .bind(status_str(item.status))
        .bind(item.kind.type_name())
        .bind(&payload)
        .execute(&mut **tx)
        .await?
        .rows_affected();

        if updated == 0 {
            let seq = Self::next_seq(tx, thread_id).await?;
            sqlx::query(
                "insert into items (thread_id, item_id, run_id, turn_id, seq, status, kind, payload) \
                 values ($1, $2, $3, $4, $5, $6, $7, $8) \
                 on conflict (thread_id, item_id) do update \
                     set status = excluded.status, \
                         kind = excluded.kind, \
                         payload = excluded.payload, \
                         updated_at = now()",
            )
            .bind(thread_id.as_uuid())
            .bind(item.id.as_uuid())
            .bind(run_id.as_uuid())
            .bind(item.turn_id.as_uuid())
            .bind(seq)
            .bind(status_str(item.status))
            .bind(item.kind.type_name())
            .bind(&payload)
            .execute(&mut **tx)
            .await?;
        }

        Ok(())
    }

    /// 线程的 item 总数（`GET /threads/{id}/status` 用，不走全量加载）。
    pub async fn count_by_thread(pool: &PgPool, thread_id: ThreadId) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as("select count(*) from items where thread_id = $1")
            .bind(thread_id.as_uuid())
            .fetch_one(pool)
            .await?;
        Ok(count)
    }

    /// 按 seq 升序取线程历史。`after` 是游标（只取 seq 更大的）。
    /// 窗口读：最近 `limit` 条（按 seq 升序返回）。
    ///
    /// 与 [`Self::list_by_thread`] 的差别只有 ORDER BY 方向与 LIMIT 的语义：
    /// 长线程上从 seq=0 扫到末尾要读满上限（实测 5000 条 ≈ 32ms / 1.6MB），
    /// 而模型的投影窗口只需要尾部。
    pub async fn list_tail(
        pool: &PgPool,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<Vec<Item>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ItemRow>(
            "select item_id, turn_id, seq, status, payload from items \
             where thread_id = $1 order by seq desc limit $2",
        )
        .bind(thread_id.as_uuid())
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await?;
        let mut items = rows
            .into_iter()
            .map(row_to_item)
            .collect::<Result<Vec<_>, _>>()?;
        items.reverse();
        Ok(items)
    }

    /// **SQL 侧游标分页**：只读需要的那一页，不把整条线程读进内存。
    ///
    /// 三个方向（与 [`ItemPageCursor`] 对应）：
    /// - `after = None, before = None` → 最新一页（`order by seq desc limit n+1`，
    ///   返回时升序）；
    /// - `before = Some(seq)` → 更旧的一页（`seq < before order by seq desc`）；
    /// - `after = Some(seq)` → 更新的一页（`seq > after order by seq asc`）。
    ///
    /// 多取一条（`limit + 1`）是为了让调用方判断"该方向还有没有下一页"；
    /// 这条不会出现在响应里。返回的 `items` **统一升序**：UI 的阅读顺序与
    /// `derive_turns` 都依赖它，前端不需要再按方向排一次。
    ///
    /// `has_older` / `has_newer` 由同一条 SQL 的两个 `exists` 给出（走
    /// `items_thread_seq` 唯一索引），调用方据此生成 `prev_cursor` / `next_cursor`。
    pub async fn list_page(
        pool: &PgPool,
        thread_id: ThreadId,
        cursor: ItemPageCursor,
        limit: usize,
    ) -> Result<ItemPage, sqlx::Error> {
        // 多取一条判断方向；调用方（store）会把它裁掉。
        let fetch = limit.saturating_add(1);
        let after = cursor
            .after
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
        let before = cursor
            .before
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX));

        // 两个方向只差页内 ORDER BY；外层统一再按升序排一次（即"内部反转"）。
        let direction = if cursor.after.is_some() {
            "asc"
        } else {
            "desc"
        };
        let sql = format!(
            "with page as ( \
                 select item_id, turn_id, seq, status, payload from items \
                 where thread_id = $1 \
                   and ($2::bigint is null or seq > $2) \
                   and ($3::bigint is null or seq < $3) \
                 order by seq {direction} limit $4 \
             ), bounds as ( \
                 select min(seq) as lo, max(seq) as hi from page \
             ) \
             select p.item_id, p.turn_id, p.seq, p.status, p.payload, \
                    exists (select 1 from items i where i.thread_id = $1 and i.seq < b.lo) as has_older, \
                    exists (select 1 from items i where i.thread_id = $1 and i.seq > b.hi) as has_newer \
             from page p cross join bounds b \
             order by p.seq asc"
        );

        let rows = sqlx::query_as::<_, ItemPageRow>(&sql)
            .bind(thread_id.as_uuid())
            .bind(after)
            .bind(before)
            .bind(i64::try_from(fetch).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await?;

        let mut items = Vec::with_capacity(rows.len());
        let mut has_older = false;
        let mut has_newer = false;
        for row in rows {
            has_older |= row.has_older;
            has_newer |= row.has_newer;
            items.push(row.into_item()?);
        }
        Ok(ItemPage {
            items,
            has_older,
            has_newer,
        })
    }

    /// 会话级 system（seq 最小的那条）：投影窗口必须把它补在最前。
    pub async fn first_system(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<Option<Item>, sqlx::Error> {
        let row = sqlx::query_as::<_, ItemRow>(
            "select item_id, turn_id, seq, status, payload from items \
             where thread_id = $1 and kind = 'system_message' order by seq asc limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await?;
        row.map(row_to_item).transpose()
    }

    /// 最后一条会话级 system 的正文（技能清单去重）。
    ///
    /// `skip_prefix`：跳过以它开头的 system。每回合追加的
    /// `[System context update]` 时间戳也是 `system_message`，但它**不是**"上一份
    /// 注入正文"——把它当兜底比较会让 hash 写失败后的下一回合重复追加整条头部。
    /// `None` = 不跳过（要"含时间戳的最后一条"时用）。
    pub async fn last_system_text(
        pool: &PgPool,
        thread_id: ThreadId,
        skip_prefix: Option<&str>,
    ) -> Result<Option<String>, sqlx::Error> {
        let payload: Option<serde_json::Value> = sqlx::query_scalar(
            "select payload from items where thread_id = $1 and kind = 'system_message' \
             and ($2::text is null \
                  or left(coalesce(payload->>'text', ''), length($2)) <> $2) \
             order by seq desc limit 1",
        )
        .bind(thread_id.as_uuid())
        .bind(skip_prefix)
        .fetch_optional(pool)
        .await?;
        Ok(payload.and_then(|value| {
            value
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        }))
    }

    /// 某个 turn 的**第一条 user item 的正文**（没有则 `None`）。
    ///
    /// retry 用它确认失败 turn 有一条用户输入可以回放（issue #122）：
    /// 审批续跑等没有 user item 的 turn 不能 retry。只读 `payload->>'text'`，
    /// 不解析整条 item（`images` 等大字段与重试无关）。
    pub async fn first_user_text(
        pool: &PgPool,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar(
            "select payload->>'text' from items \
             where thread_id = $1 and turn_id = $2 and kind = 'user_message' \
             order by seq asc limit 1",
        )
        .bind(thread_id.as_uuid())
        .bind(turn_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 每条 turn 的首个 seq（`min(seq)`），按 seq 升序。
    ///
    /// `GET /threads/{id}?before_turn=N` 的锚点：`turn_index` 按"首条 item 的
    /// seq"排序（与 `derive_turns` 同源），所以第 N 行就是第 N 回合的起点。
    /// 一条聚合查询，不读 items 全表。
    pub async fn turn_start_seqs(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<Vec<(roostbot_core::TurnId, u64)>, sqlx::Error> {
        let rows: Vec<(uuid::Uuid, i64)> = sqlx::query_as(
            "select turn_id, min(seq) as first_seq from items where thread_id = $1 \
             group by turn_id order by first_seq asc",
        )
        .bind(thread_id.as_uuid())
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(turn_id, first_seq)| {
                (
                    roostbot_core::TurnId::from_uuid(turn_id),
                    u64::try_from(first_seq).unwrap_or(0),
                )
            })
            .collect())
    }

    /// 批量 upsert：一个事务里分配连续 seq、一次多行插入。
    ///
    /// 逐条 upsert 每条要 3 条语句 + 一次 commit（实测 0.67ms/条）；一个回合
    /// 几十条 item 就是几十次 fsync。这里把 N 条压成 3 条语句一次提交。
    pub async fn upsert_many(
        pool: &PgPool,
        thread_id: ThreadId,
        run_id: RunId,
        items: &[Item],
    ) -> Result<(), sqlx::Error> {
        if items.is_empty() {
            return Ok(());
        }
        let mut tx = pool.begin().await?;
        Self::upsert_many_in_tx(&mut tx, thread_id, run_id, items).await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`Self::upsert_many`] 的事务内版本：调用方负责 begin / commit。
    ///
    /// 压缩写入（`ThreadStore::append_compaction`）要在**同一个事务**里先做快照
    /// 校验（锁 `threads` 行 + 检查 running run / 最新 run / 历史尾部），再用它
    /// 追加 items；校验和写入拆成两个事务就会留出竞态窗口。
    pub async fn upsert_many_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        thread_id: ThreadId,
        run_id: RunId,
        items: &[Item],
    ) -> Result<(), sqlx::Error> {
        if items.is_empty() {
            return Ok(());
        }
        // 同一批里可能既有 `started` 又有 `completed`（同一个 item id）：只保留后到的那条，
        // 否则会多写一遍、并白白消耗一个 seq。
        let mut latest: std::collections::BTreeMap<uuid::Uuid, &Item> =
            std::collections::BTreeMap::new();
        for item in items {
            latest.insert(item.id.as_uuid(), item);
        }
        let items: Vec<&Item> = latest.into_values().collect();

        // 哪些是**已存在**的（只更新内容，不消耗 seq）。
        let ids: Vec<uuid::Uuid> = items.iter().map(|item| item.id.as_uuid()).collect();
        let existing: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select item_id from items where thread_id = $1 and item_id = any($2)",
        )
        .bind(thread_id.as_uuid())
        .bind(&ids)
        .fetch_all(&mut **tx)
        .await?;

        let new_count = items.len() - existing.len();
        let base_seq = if new_count == 0 {
            0
        } else {
            let (last,): (i64,) = sqlx::query_as(
                "update threads set next_seq = next_seq + $2, updated_at = now() \
                 where id = $1 returning next_seq",
            )
            .bind(thread_id.as_uuid())
            .bind(i64::try_from(new_count).unwrap_or(i64::MAX))
            .fetch_one(&mut **tx)
            .await?;
            last - i64::try_from(new_count).unwrap_or(i64::MAX) + 1
        };

        let mut next_seq = base_seq;
        for item in items {
            let payload = serde_json::to_value(&item.kind)
                .map_err(|err| sqlx::Error::Encode(Box::new(err)))?;
            if existing.contains(&item.id.as_uuid()) {
                sqlx::query(
                    "update items set status = $3, kind = $4, payload = $5, updated_at = now() \
                     where thread_id = $1 and item_id = $2",
                )
                .bind(thread_id.as_uuid())
                .bind(item.id.as_uuid())
                .bind(status_str(item.status))
                .bind(item.kind.type_name())
                .bind(&payload)
                .execute(&mut **tx)
                .await?;
            } else {
                sqlx::query(
                    "insert into items (thread_id, item_id, run_id, turn_id, seq, status, kind, payload) \
                     values ($1, $2, $3, $4, $5, $6, $7, $8) \
                     on conflict (thread_id, item_id) do update \
                         set status = excluded.status, kind = excluded.kind, \
                             payload = excluded.payload, updated_at = now()",
                )
                .bind(thread_id.as_uuid())
                .bind(item.id.as_uuid())
                .bind(run_id.as_uuid())
                .bind(item.turn_id.as_uuid())
                .bind(next_seq)
                .bind(status_str(item.status))
                .bind(item.kind.type_name())
                .bind(&payload)
                .execute(&mut **tx)
                .await?;
                next_seq += 1;
            }
        }
        Ok(())
    }

    /// 事务内读整条线程的 items（按 `seq` 升序）。
    ///
    /// 压缩写入（`ThreadStore::append_compaction`）在拿到 `threads` 行锁之后用它
    /// 重算历史内容指纹：id / 尾部不变但内容被原地更新时，快照校验也必须失败。
    pub async fn list_all_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        thread_id: ThreadId,
    ) -> Result<Vec<Item>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ItemRow>(
            "select item_id, turn_id, seq, status, payload from items \
             where thread_id = $1 order by seq asc",
        )
        .bind(thread_id.as_uuid())
        .fetch_all(&mut **tx)
        .await?;
        rows.into_iter().map(row_to_item).collect()
    }

    pub async fn list_by_thread(
        pool: &PgPool,
        thread_id: ThreadId,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Item>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ItemRow>(
            "select item_id, turn_id, seq, status, payload from items \
             where thread_id = $1 and seq > $2 order by seq asc limit $3",
        )
        .bind(thread_id.as_uuid())
        .bind(i64::try_from(after.unwrap_or(0)).unwrap_or(0))
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await?;

        rows.into_iter().map(row_to_item).collect()
    }
}

const fn status_str(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Started => "started",
        ItemStatus::Completed => "completed",
        ItemStatus::Failed => "failed",
    }
}

fn status_from_str(raw: &str) -> ItemStatus {
    match raw {
        "started" => ItemStatus::Started,
        // 数据库允许 'cancelled'，协议里的 ItemStatus 还没有这个取值；
        // 读取时按失败处理，避免把未完成 item 伪装成完成。
        "failed" | "cancelled" => ItemStatus::Failed,
        _ => ItemStatus::Completed,
    }
}

fn row_to_item(row: ItemRow) -> Result<Item, sqlx::Error> {
    let kind: ItemKind =
        serde_json::from_value(row.payload).map_err(|err| sqlx::Error::Decode(Box::new(err)))?;
    Ok(Item {
        id: ItemId::from_uuid(row.item_id),
        turn_id: TurnId::from_uuid(row.turn_id),
        seq: Some(u64::try_from(row.seq).unwrap_or(0)),
        status: status_from_str(&row.status),
        kind,
    })
}

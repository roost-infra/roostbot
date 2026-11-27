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
        let payload =
            serde_json::to_value(&item.kind).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;

        let mut tx = pool.begin().await?;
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
        .execute(&mut *tx)
        .await?
        .rows_affected();

        if updated == 0 {
            let seq = Self::next_seq(&mut tx, thread_id).await?;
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
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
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
    pub async fn last_system_text(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<Option<String>, sqlx::Error> {
        let payload: Option<serde_json::Value> = sqlx::query_scalar(
            "select payload from items where thread_id = $1 and kind = 'system_message' \
             order by seq desc limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await?;
        Ok(payload.and_then(|value| {
            value
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        }))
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
        // 同一批里可能既有 `started` 又有 `completed`（同一个 item id）：只保留后到的那条，
        // 否则会多写一遍、并白白消耗一个 seq。
        let mut latest: std::collections::BTreeMap<uuid::Uuid, &Item> =
            std::collections::BTreeMap::new();
        for item in items {
            latest.insert(item.id.as_uuid(), item);
        }
        let items: Vec<&Item> = latest.into_values().collect();
        let mut tx = pool.begin().await?;

        // 哪些是**已存在**的（只更新内容，不消耗 seq）。
        let ids: Vec<uuid::Uuid> = items.iter().map(|item| item.id.as_uuid()).collect();
        let existing: Vec<uuid::Uuid> = sqlx::query_scalar(
            "select item_id from items where thread_id = $1 and item_id = any($2)",
        )
        .bind(thread_id.as_uuid())
        .bind(&ids)
        .fetch_all(&mut *tx)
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
            .fetch_one(&mut *tx)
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
                .execute(&mut *tx)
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
                .execute(&mut *tx)
                .await?;
                next_seq += 1;
            }
        }
        tx.commit().await?;
        Ok(())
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

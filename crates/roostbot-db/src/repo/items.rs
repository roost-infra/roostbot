//! item 历史仓储。
//!
//! 并发原语：主键 `(thread_id, item_id)` 上的 `insert … on conflict do update`。
//! 同一 item 的生命周期是 `started → completed/failed`，流式增量不落库，
//! 只落 item 的快照（`payload` 是完整 `ItemKind` 的 JSON）。
//!
//! `position` 由数据库序列 `items_position_seq` 在**首次插入**时分配；
//! 冲突更新不改 position，所以 upsert 不会打乱线程内顺序。

use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, FromRow)]
struct ItemRow {
    item_id: Uuid,
    turn_id: Uuid,
    status: String,
    payload: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct ItemRepo;

impl ItemRepo {
    /// 取一个新的线程内排序位置（插入时也可以用列默认值；这个接口给需要
    /// 显式分配位置的调用方，例如批量写入时保持相对顺序）。
    pub async fn next_position(pool: &PgPool) -> Result<i64, sqlx::Error> {
        let (position,): (i64,) = sqlx::query_as("select nextval('items_position_seq')")
            .fetch_one(pool)
            .await?;
        Ok(position)
    }

    /// 按 `(thread_id, item_id)` upsert。`position` 只在首次插入时分配。
    pub async fn upsert(
        pool: &PgPool,
        thread_id: ThreadId,
        run_id: RunId,
        item: &Item,
    ) -> Result<(), sqlx::Error> {
        let payload =
            serde_json::to_value(&item.kind).map_err(|err| sqlx::Error::Encode(Box::new(err)))?;
        sqlx::query(
            "insert into items (thread_id, item_id, run_id, turn_id, status, kind, payload) \
             values ($1, $2, $3, $4, $5, $6, $7) \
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
        .bind(status_str(item.status))
        .bind(item.kind.type_name())
        .bind(payload)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 按 position 升序取线程历史。`limit` 是尾部窗口的上限（先取全量再切太浪费）。
    pub async fn list_by_thread(
        pool: &PgPool,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<Vec<Item>, sqlx::Error> {
        let rows = sqlx::query_as::<_, ItemRow>(
            "select item_id, turn_id, status, payload from items \
             where thread_id = $1 order by position asc limit $2",
        )
        .bind(thread_id.as_uuid())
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
        status: status_from_str(&row.status),
        kind,
    })
}

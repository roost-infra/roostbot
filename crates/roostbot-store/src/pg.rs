//! Postgres 实现：包一层 `PgPool` + `roostbot-db` 的仓储。
//!
//! 与内存实现的差异（也是待补的契约缺口）：
//! - `threads` 表没有 `parent_thread_id` 列，读出来的 `Thread.parent_thread_id` 恒为 `None`；
//! - 没有 `turns` 表，`StoredThread.turns` 恒为空；turn 的终态只体现在
//!   `runs.status`（`TurnFinished` → `RunRepo::finalize`）。

use async_trait::async_trait;
use roostbot_core::ThreadId;
use roostbot_db::{ItemRepo, RunRepo, RunStatusDb, ThreadRepo};
use roostbot_protocol::{Thread, TurnStatus};
use sqlx::PgPool;

use crate::{StoreError, StoredThread, ThreadEvent, ThreadStore};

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

#[async_trait]
impl ThreadStore for PgThreadStore {
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError> {
        ThreadRepo::upsert(&self.pool, thread.id, user_id, thread.title.as_deref())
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
        let items = ItemRepo::list_by_thread(&self.pool, thread_id, DEFAULT_ITEM_LIMIT)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(StoredThread {
            thread: Some(Thread {
                id: ThreadId::from_uuid(row.id),
                title: row.title,
                parent_thread_id: None,
            }),
            turns: Vec::new(),
            items,
        })
    }

    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError> {
        match event {
            // turn 没有独立的表：起跑时保证 run 行存在（items.run_id 有外键）。
            ThreadEvent::TurnStarted(turn) => {
                RunRepo::start_with_id(&self.pool, turn.run_id, thread_id)
                    .await
                    .map_err(|err| db_error(&err))
            }
            ThreadEvent::ItemUpserted { run_id, item } => {
                ItemRepo::upsert(&self.pool, thread_id, run_id, &item)
                    .await
                    .map_err(|err| db_error(&err))
            }
            ThreadEvent::TurnFinished { run_id, status, .. } => {
                RunRepo::finalize(&self.pool, run_id, run_status(status), None)
                    .await
                    .map(|_| ())
                    .map_err(|err| db_error(&err))
            }
        }
    }

    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError> {
        let rows = ThreadRepo::list(&self.pool, limit)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows
            .into_iter()
            .map(|row| Thread {
                id: ThreadId::from_uuid(row.id),
                title: row.title,
                parent_thread_id: None,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use roostbot_protocol::{Item, ItemId, ItemKind, ItemStatus, Turn, TurnStatus};

    use super::*;
    use crate::{HistoryProjection, ProjectionPolicy};
    use roostbot_core::{RunId, TurnId};

    fn item(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::UserMessage { text: text.into() },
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
            .create(
                Thread {
                    id: thread_id,
                    title: Some("pg 测试".into()),
                    parent_thread_id: None,
                },
                "user-test",
            )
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
            ItemKind::UserMessage { text } if text == "第一句"
        ));
        assert!(matches!(
            &stored.items[1].kind,
            ItemKind::UserMessage { text } if text == "第二句"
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

//! Postgres 实现：包一层 `PgPool` + `roostbot-db` 的仓储。
//!
//! 与内存实现的差异（也是待补的契约缺口）：
//! - `threads` 表没有 `parent_thread_id` 列，读出来的 `Thread.parent_thread_id` 恒为 `None`；
//! - 没有 `turns` 表，`StoredThread.turns` 恒为空；turn 的终态只体现在
//!   `runs.status`（`TurnFinished` → `RunRepo::finalize`）。

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId, WorkspaceId};
use roostbot_db::{ItemRepo, NewWorkspace, RunRepo, RunStatusDb, ThreadRepo, WorkspaceRepo};
use roostbot_protocol::{Thread, TurnStatus, Workspace, WorkspaceAccess, WorkspaceStatus};
use sqlx::PgPool;

use crate::{StoreError, StoredThread, ThreadEvent, ThreadStore, WorkspaceStore};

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
        ThreadRepo::upsert(
            &self.pool,
            thread.id,
            user_id,
            thread.title.as_deref(),
            // nil UUID 视为"未指定工作区"，落库为 NULL。
            (!thread.workspace_id.as_uuid().is_nil()).then_some(thread.workspace_id.as_uuid()),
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
        Ok(rows.into_iter().map(|row| thread_from_row(&row)).collect())
    }
    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError> {
        // 权威在数据库：部分唯一索引 `runs_one_running_per_thread`。
        // 唯一冲突 = 该线程已有在跑的回合 → 409 turn_in_progress。
        match RunRepo::start_with_id(&self.pool, run_id, thread_id).await {
            Ok(()) => Ok(()),
            Err(err) if is_unique_violation(&err) => {
                Err(StoreError::Conflict("该线程已有在跑的回合".to_owned()))
            }
            Err(err) => Err(db_error(&err)),
        }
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

    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        Ok(ThreadRepo::get(&self.pool, thread_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(|row| row.user_id))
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
        parent_thread_id: None,
        settings,
        updated_at: row.updated_at.clone(),
    }
}

/// Postgres 唯一约束冲突。
fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

// ---------------------------------------------------------------- 工作区

#[derive(Debug, Clone)]
pub struct PgWorkspaceStore {
    pool: PgPool,
}

impl PgWorkspaceStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn workspace_from_row(row: &roostbot_db::WorkspaceRow) -> Result<Workspace, StoreError> {
    let access: WorkspaceAccess = row
        .access
        .parse()
        .map_err(|reason: String| StoreError::Unavailable(reason))?;
    let status: WorkspaceStatus = row
        .status
        .parse()
        .map_err(|reason: String| StoreError::Unavailable(reason))?;
    Ok(Workspace {
        id: WorkspaceId::from_uuid(row.id),
        owner_id: row.user_id.clone(),
        name: row.name.clone(),
        description: row.description.clone(),
        access,
        status,
        root_path: row.root_path.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    })
}

#[async_trait]
impl WorkspaceStore for PgWorkspaceStore {
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let new = NewWorkspace {
            id: workspace.id,
            user_id: &workspace.owner_id,
            name: &workspace.name,
            description: workspace.description.as_deref(),
            access: workspace.access.as_str(),
            root_path: &workspace.root_path,
        };
        let row = WorkspaceRepo::create(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        workspace_from_row(&row)
    }

    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError> {
        let row = WorkspaceRepo::get(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?;
        row.as_ref().map(workspace_from_row).transpose()
    }

    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError> {
        let rows = WorkspaceRepo::list_by_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))?;
        rows.iter().map(workspace_from_row).collect()
    }

    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let row = WorkspaceRepo::update(
            &self.pool,
            workspace.id,
            &workspace.owner_id,
            &workspace.name,
            workspace.description.as_deref(),
            workspace.access.as_str(),
        )
        .await
        .map_err(|err| db_error(&err))?;
        let row = row.ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        workspace_from_row(&row)
    }

    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError> {
        WorkspaceRepo::delete(&self.pool, workspace_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let new = NewWorkspace {
            id: workspace.id,
            user_id: &workspace.owner_id,
            name: "home",
            description: workspace.description.as_deref(),
            access: workspace.access.as_str(),
            root_path: &workspace.root_path,
        };
        let row = WorkspaceRepo::ensure_home(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        workspace_from_row(&row)
    }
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

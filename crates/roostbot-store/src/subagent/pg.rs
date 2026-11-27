//! 子代理登记表的 Postgres 实现。
//!
//! 并发规则在 SQL 里：`subagents_running_slot` 是
//! `(parent_thread_id, slot) where status = 'running'` 的部分唯一索引。
//! 插入遇到唯一冲突就换槽重试，全部槽位被抢走才回 `Full` —— 多副本部署下
//! 这条上限也成立（不是进程内的计数器）。

use async_trait::async_trait;
use roostbot_core::{RunId, ThreadId, TurnId};
use sqlx::PgPool;
use uuid::Uuid;

use super::{
    MAX_NAME_LEN, NewSubAgent, SubAgentRecord, SubAgentStatus, SubAgentStore, SubAgentStoreError,
};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgSubAgentStore {
    pool: PgPool,
}

impl PgSubAgentStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// 时间戳形状与其它存储一致（UTC、毫秒、`Z`）；字符串序 = 时间序。
const ROW_COLUMNS: &str = "name, child_thread_id, parent_thread_id, user_id, parent_turn_id, \
     depth, slot, \
     status, role, run_id, turn_id, summary, \
     to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
     to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, sqlx::FromRow)]
struct SubAgentRow {
    name: String,
    child_thread_id: Uuid,
    parent_thread_id: Uuid,
    user_id: String,
    parent_turn_id: Uuid,
    depth: i32,
    slot: i32,
    status: String,
    role: Option<String>,
    run_id: Uuid,
    turn_id: Uuid,
    summary: Option<String>,
    created_at: String,
    updated_at: String,
}

fn record_from_row(row: SubAgentRow) -> Result<SubAgentRecord, StoreError> {
    let status = SubAgentStatus::parse(&row.status)
        .ok_or_else(|| StoreError::Unavailable(format!("subagents.status 非法: {}", row.status)))?;
    Ok(SubAgentRecord {
        name: row.name,
        thread_id: ThreadId::from_uuid(row.child_thread_id),
        parent_thread_id: ThreadId::from_uuid(row.parent_thread_id),
        user_id: row.user_id,
        parent_turn_id: TurnId::from_uuid(row.parent_turn_id),
        depth: u32::try_from(row.depth).unwrap_or(0),
        slot: u32::try_from(row.slot).unwrap_or(0),
        status,
        role: row.role,
        run_id: RunId::from_uuid(row.run_id),
        turn_id: TurnId::from_uuid(row.turn_id),
        summary: row.summary,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(database) if database.code().as_deref() == Some("23505"))
}

/// 当前被占用的槽位（只算 `running`）。
async fn used_slots(pool: &PgPool, parent: ThreadId) -> Result<Vec<i32>, StoreError> {
    sqlx::query_scalar(
        "select slot from subagents where parent_thread_id = $1 and status = 'running'",
    )
    .bind(parent.as_uuid())
    .fetch_all(pool)
    .await
    .map_err(|err| db_error(&err))
}

/// 挑一个不在 `used` 里的槽位。
fn pick_slot(used: &[i32], max: u32) -> Option<u32> {
    (1..=max).find(|slot| {
        let slot = i32::try_from(*slot).unwrap_or(i32::MAX);
        !used.contains(&slot)
    })
}

impl PgSubAgentStore {
    async fn load_row(&self, name: &str) -> Result<Option<SubAgentRecord>, StoreError> {
        let row = sqlx::query_as::<_, SubAgentRow>(&format!(
            "select {ROW_COLUMNS} from subagents where name = $1"
        ))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        row.map(record_from_row).transpose()
    }
}

#[async_trait]
impl SubAgentStore for PgSubAgentStore {
    async fn register(
        &self,
        new: NewSubAgent<'_>,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError> {
        let name = new.name.trim();
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(SubAgentStoreError::Duplicate(new.name.to_owned()));
        }
        let taken: Option<(String,)> =
            sqlx::query_as("select name from subagents where name = $1 or child_thread_id = $2")
                .bind(name)
                .bind(new.thread_id.as_uuid())
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| SubAgentStoreError::Store(db_error(&err)))?;
        if taken.is_some() {
            return Err(SubAgentStoreError::Duplicate(name.to_owned()));
        }

        // 最多重试 `max_concurrency + 1` 次：每次唯一冲突都说明另一个副本刚抢走
        // 了同一个槽，重新读一次占用集合再挑。
        for _ in 0..=max_concurrency {
            let used = used_slots(&self.pool, new.parent_thread_id)
                .await
                .map_err(SubAgentStoreError::Store)?;
            let Some(slot) = pick_slot(&used, max_concurrency) else {
                return Err(SubAgentStoreError::Full {
                    limit: max_concurrency,
                });
            };
            let inserted = sqlx::query(
                "insert into subagents \
                 (name, child_thread_id, parent_thread_id, user_id, parent_turn_id, depth, \
                  slot, status, role, run_id, turn_id) \
                 values ($1, $2, $3, $4, $5, $6, $7, 'running', $8, $9, $10)",
            )
            .bind(name)
            .bind(new.thread_id.as_uuid())
            .bind(new.parent_thread_id.as_uuid())
            .bind(new.user_id)
            .bind(new.parent_turn_id.as_uuid())
            .bind(i32::try_from(new.depth).unwrap_or(i32::MAX))
            .bind(i32::try_from(slot).unwrap_or(i32::MAX))
            .bind(new.role)
            .bind(new.run_id.as_uuid())
            .bind(new.turn_id.as_uuid())
            .execute(&self.pool)
            .await;
            match inserted {
                Ok(_) => {
                    return self
                        .load_row(name)
                        .await
                        .map_err(SubAgentStoreError::Store)?
                        .ok_or_else(|| SubAgentStoreError::NotFound(name.to_owned()));
                }
                // 槽位被抢：换一个再试。名字/线程冲突在上面已经挡过。
                Err(err) if unique_violation(&err) => {}
                Err(err) => return Err(SubAgentStoreError::Store(db_error(&err))),
            }
        }
        Err(SubAgentStoreError::Full {
            limit: max_concurrency,
        })
    }

    async fn get(&self, name: &str) -> Result<Option<SubAgentRecord>, StoreError> {
        self.load_row(name).await
    }

    async fn by_thread(&self, thread_id: ThreadId) -> Result<Option<SubAgentRecord>, StoreError> {
        let row = sqlx::query_as::<_, SubAgentRow>(&format!(
            "select {ROW_COLUMNS} from subagents where child_thread_id = $1"
        ))
        .bind(thread_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        row.map(record_from_row).transpose()
    }

    async fn list_by_parent(
        &self,
        parent_thread_id: ThreadId,
        user_id: &str,
    ) -> Result<Vec<SubAgentRecord>, StoreError> {
        let rows = sqlx::query_as::<_, SubAgentRow>(&format!(
            "select {ROW_COLUMNS} from subagents \
             where parent_thread_id = $1 and user_id = $2 order by created_at, name"
        ))
        .bind(parent_thread_id.as_uuid())
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        rows.into_iter().map(record_from_row).collect()
    }

    async fn reopen(
        &self,
        name: &str,
        run_id: RunId,
        turn_id: TurnId,
        max_concurrency: u32,
    ) -> Result<SubAgentRecord, SubAgentStoreError> {
        let Some(current) = self
            .load_row(name)
            .await
            .map_err(SubAgentStoreError::Store)?
        else {
            return Err(SubAgentStoreError::NotFound(name.to_owned()));
        };
        if current.status == SubAgentStatus::Running {
            return Err(SubAgentStoreError::Running(name.to_owned()));
        }

        for _ in 0..=max_concurrency {
            let used = used_slots(&self.pool, current.parent_thread_id)
                .await
                .map_err(SubAgentStoreError::Store)?;
            let Some(slot) = pick_slot(&used, max_concurrency) else {
                return Err(SubAgentStoreError::Full {
                    limit: max_concurrency,
                });
            };
            let updated = sqlx::query(
                "update subagents set status = 'running', slot = $2, run_id = $3, \
                 turn_id = $4, summary = null, updated_at = now() \
                 where name = $1 and status <> 'running'",
            )
            .bind(name)
            .bind(i32::try_from(slot).unwrap_or(i32::MAX))
            .bind(run_id.as_uuid())
            .bind(turn_id.as_uuid())
            .execute(&self.pool)
            .await;
            match updated {
                Ok(result) if result.rows_affected() > 0 => {
                    return self
                        .load_row(name)
                        .await
                        .map_err(SubAgentStoreError::Store)?
                        .ok_or_else(|| SubAgentStoreError::NotFound(name.to_owned()));
                }
                // 行被并发改成了 running：按"仍在跑"回答。
                Ok(_) => return Err(SubAgentStoreError::Running(name.to_owned())),
                Err(err) if unique_violation(&err) => {}
                Err(err) => return Err(SubAgentStoreError::Store(db_error(&err))),
            }
        }
        Err(SubAgentStoreError::Full {
            limit: max_concurrency,
        })
    }

    async fn finish(
        &self,
        name: &str,
        status: SubAgentStatus,
        summary: Option<&str>,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "update subagents set status = $2, summary = coalesce($3, summary), \
             updated_at = now() where name = $1 and status = 'running'",
        )
        .bind(name)
        .bind(status.as_str())
        .bind(summary)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|err| db_error(&err))
    }

    async fn remove(&self, name: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("delete from subagents where name = $1")
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(result.rows_affected() > 0)
    }
}

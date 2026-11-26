//! run ledger。
//!
//! 并发原语：
//! - 创建时依赖部分唯一索引 `runs_one_running_per_thread`（同线程唯一 running）；
//! - 终结用 CAS：`UPDATE … WHERE id = $1 AND status = 'running'`，只有一次能成功。

use chrono::{DateTime, Utc};
use roostbot_core::{RunId, ThreadId};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatusDb {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatusDb {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    /// 是否为终态（终态不可再迁移）。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct Run {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub status: String,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default)]
pub struct RunRepo;

impl RunRepo {
    /// 开一个 run。同线程已有 running 时返回 `Err(sqlx::Error::Database)`（唯一冲突），
    /// 调用方翻译成 409。
    pub async fn create(pool: &PgPool, thread_id: ThreadId) -> Result<RunId, sqlx::Error> {
        let id = RunId::now();
        sqlx::query("insert into runs (id, thread_id, status) values ($1, $2, 'running')")
            .bind(id.as_uuid())
            .bind(thread_id.as_uuid())
            .execute(pool)
            .await?;
        Ok(id)
    }

    /// 用调用方已经生成好的 `run_id` 落一行 running。
    ///
    /// 与 [`RunRepo::create`] 的区别：id 由上层（HTTP 已回给客户端）决定。
    /// 冲突时静默跳过（重放 / 重复 append 不应让回合失败）。
    pub async fn start_with_id(
        pool: &PgPool,
        run_id: RunId,
        thread_id: ThreadId,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            // 只忽略**主键**冲突（幂等重放同一个 run_id）。
            // 不能写成裸 `on conflict do nothing`：那会把
            // `runs_one_running_per_thread` 的唯一冲突一起吞掉，
            // 于是"同线程第二个回合"变成静默成功，API 回 503 而不是 409。
            "insert into runs (id, thread_id, status) values ($1, $2, 'running') \
             on conflict (id) do nothing",
        )
        .bind(run_id.as_uuid())
        .bind(thread_id.as_uuid())
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 终结一个 run。返回 `true` 表示本次迁移生效（CAS 赢家）。
    pub async fn finalize(
        pool: &PgPool,
        run_id: RunId,
        status: RunStatusDb,
        error: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update runs set status = $2, error = $3, finished_at = now() \
             where id = $1 and status = 'running'",
        )
        .bind(run_id.as_uuid())
        .bind(status.as_str())
        .bind(error)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn get(pool: &PgPool, run_id: RunId) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(
            "select id, thread_id, status, error, started_at, finished_at from runs where id = $1",
        )
        .bind(run_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 追加事件。`(run_id, seq)` 是主键，重复序号会被数据库拒绝。
    pub async fn append_event(
        pool: &PgPool,
        run_id: RunId,
        seq: i64,
        lane: &str,
        payload: &serde_json::Value,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("insert into events (run_id, seq, lane, payload) values ($1, $2, $3, $4)")
            .bind(run_id.as_uuid())
            .bind(seq)
            .bind(lane)
            .bind(payload)
            .execute(pool)
            .await?;
        Ok(())
    }
}

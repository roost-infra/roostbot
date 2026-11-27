//! PTC 运行账本（`ptc_runs`）的读写。
//!
//! 与 `command_jobs`（交棒命令账本）的关系见迁移 `0024_ptc_runs.sql` 的注释：
//! **机制相同、表分开**。这里只负责"登记一行 → 收口一行"，不解释状态，
//! 也不猜终态（进程崩掉留下的 `running` 行由人工判断）。
//!
//! 并发原语：
//! - `finish` 是 `update … where status = 'running'`（CAS）：重复收口不覆盖先到的那次；
//! - 没有 `claim_*`：PTC 是同步等待，没有 watcher 来抢行。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};

/// 一行的原样投影。
#[derive(Debug, Clone, FromRow)]
pub struct PtcRunRow {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub run_id: uuid::Uuid,
    pub turn_id: Option<uuid::Uuid>,
    pub status: String,
    pub code: String,
    pub code_bytes: i32,
    pub capabilities: serde_json::Value,
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub duration_ms: Option<i64>,
    pub stdout: String,
    pub stderr: String,
    pub artifacts: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

/// 执行前写入的一行。
#[derive(Debug, Clone)]
pub struct NewPtcRunRow {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub run_id: uuid::Uuid,
    pub turn_id: Option<uuid::Uuid>,
    pub code: String,
    pub code_bytes: i32,
    pub capabilities: serde_json::Value,
}

/// 收口时写入的终态。
#[derive(Debug, Clone)]
pub struct PtcRunOutcomeRow {
    pub status: String,
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub duration_ms: i64,
    pub stdout: String,
    pub stderr: String,
    pub artifacts: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct PtcRunRepo;

const COLUMNS: &str = "id, thread_id, run_id, turn_id, status, code, code_bytes, capabilities, \
                       exit_code, killed, duration_ms, stdout, stderr, artifacts, created_at, \
                       ended_at";

impl PtcRunRepo {
    /// 执行前登记一行 `running`。
    pub async fn start(pool: &PgPool, run: &NewPtcRunRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into ptc_runs (id, thread_id, run_id, turn_id, code, code_bytes, capabilities) \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(run.id)
        .bind(run.thread_id)
        .bind(run.run_id)
        .bind(run.turn_id)
        .bind(&run.code)
        .bind(run.code_bytes)
        .bind(&run.capabilities)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 收口：写终态并落全量输出与产物清单。
    ///
    /// `where status = 'running'`：重复收口（理论上不该发生）不覆盖先到的终态。
    pub async fn finish(
        pool: &PgPool,
        id: uuid::Uuid,
        outcome: &PtcRunOutcomeRow,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update ptc_runs set status = $2, exit_code = $3, killed = $4, duration_ms = $5, \
                 stdout = $6, stderr = $7, artifacts = $8, ended_at = now() \
             where id = $1 and status = 'running'",
        )
        .bind(id)
        .bind(&outcome.status)
        .bind(outcome.exit_code)
        .bind(outcome.killed)
        .bind(outcome.duration_ms)
        .bind(&outcome.stdout)
        .bind(&outcome.stderr)
        .bind(&outcome.artifacts)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 单条（测试 / 诊断用）。
    pub async fn get(pool: &PgPool, id: uuid::Uuid) -> Result<Option<PtcRunRow>, sqlx::Error> {
        let sql = format!("select {COLUMNS} from ptc_runs where id = $1");
        sqlx::query_as::<_, PtcRunRow>(&sql)
            .bind(id)
            .fetch_optional(pool)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_match_the_row_struct() {
        // 行结构与 `select` 的列必须一一对应，否则 FromRow 在运行期才炸。
        let columns: Vec<&str> = COLUMNS.split(',').map(str::trim).collect();
        assert_eq!(
            columns,
            vec![
                "id",
                "thread_id",
                "run_id",
                "turn_id",
                "status",
                "code",
                "code_bytes",
                "capabilities",
                "exit_code",
                "killed",
                "duration_ms",
                "stdout",
                "stderr",
                "artifacts",
                "created_at",
                "ended_at",
            ]
        );
    }
}

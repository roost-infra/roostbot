//! 交棒命令账本（`command_jobs`）的读写。
//!
//! 与 `jobs` 表（worker 的延迟任务队列）是两件事：
//!
//! | 表 | 谁写 | 回答什么 |
//! |---|---|---|
//! | `jobs` | 控制面 / worker 自己 | "下一次清扫什么时候跑" |
//! | `command_jobs` | `run_command` 的交棒、进程内等待器 | "这一条 agent 命令跑完了吗" |
//!
//! 并发原语（都写在 SQL 里，不靠应用层"先查再写"）：
//! - `claim_finished` / `claim_still_running` 用 `update … returning` 认领
//!   `notified_at`：多 worker 并发扫，同一条只会被一个人拿到（`skip locked` 让
//!   拿不到的人直接跳过，不排队等）；
//! - `finish` 把 `notified_at` 清回 null，让 watcher 再写一次终态 item。
//!
//! **没有**在这里做"查 provider 状态判断命令是否结束"：provider 只提供机器生命周期，
//! 不提供"某条命令的进度"（`SandboxProvider` 的 8 个方法里没有执行状态）。
//! 命令是否结束由**持有 `ExecServer` 未来的那个任务**说了算；进程重启会丢等待器，
//! 此时 watcher 只会回写"仍在运行"，不会猜一个终态。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};

/// 一行的原样投影。时间字段留给上层判断，仓储不解释。
#[derive(Debug, Clone, FromRow)]
pub struct CommandJobRow {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub run_id: uuid::Uuid,
    pub turn_id: Option<uuid::Uuid>,
    pub command: String,
    pub wait_secs: i32,
    pub status: String,
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub notified_at: Option<DateTime<Utc>>,
}

/// 交棒时写入的一行。
#[derive(Debug, Clone)]
pub struct NewCommandJobRow {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub run_id: uuid::Uuid,
    pub turn_id: Option<uuid::Uuid>,
    pub command: String,
    pub wait_secs: i32,
}

#[derive(Debug, Clone, Default)]
pub struct CommandJobRepo;

const COLUMNS: &str = "id, thread_id, run_id, turn_id, command, wait_secs, status, exit_code, \
                       stdout_tail, stderr_tail, started_at, ended_at, notified_at";

impl CommandJobRepo {
    /// 登记一条仍在运行的命令。
    pub async fn start(pool: &PgPool, job: &NewCommandJobRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into command_jobs (id, thread_id, run_id, turn_id, command, wait_secs) \
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(job.id)
        .bind(job.thread_id)
        .bind(job.run_id)
        .bind(job.turn_id)
        .bind(&job.command)
        .bind(job.wait_secs)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 收口：写终态并清掉回写标记（watcher 会据此再写一次 item）。
    ///
    /// 已经收口过的行**不再被覆盖**（`where status = 'running'`）：等待器与 watcher
    /// 都可能在收口路径上，先到的那次才是事实。
    pub async fn finish(
        pool: &PgPool,
        id: uuid::Uuid,
        status: &str,
        exit_code: Option<i32>,
        stdout_tail: &str,
        stderr_tail: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update command_jobs set status = $2, exit_code = $3, stdout_tail = $4, \
                 stderr_tail = $5, ended_at = now(), notified_at = null \
             where id = $1 and status = 'running'",
        )
        .bind(id)
        .bind(status)
        .bind(exit_code)
        .bind(stdout_tail)
        .bind(stderr_tail)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// watcher：认领"已结束但还没回写 item"的行。
    pub async fn claim_finished(
        pool: &PgPool,
        limit: i64,
    ) -> Result<Vec<CommandJobRow>, sqlx::Error> {
        let sql = format!(
            "update command_jobs set notified_at = now() \
             where id in ( \
                 select id from command_jobs \
                 where status <> 'running' and notified_at is null \
                 order by coalesce(ended_at, started_at) \
                 for update skip locked \
                 limit $1 \
             ) \
             returning {COLUMNS}"
        );
        sqlx::query_as::<_, CommandJobRow>(&sql)
            .bind(limit)
            .fetch_all(pool)
            .await
    }

    /// watcher：认领"仍在跑、且已超过 `wait_secs + grace`"的行。
    ///
    /// 这些行对应的回合多半已经结束（取消不杀 job），回写一条 `still_running` 的
    /// item 告知用户它还在跑 —— 不猜终态，也不杀它。
    pub async fn claim_still_running(
        pool: &PgPool,
        grace_secs: i64,
        limit: i64,
    ) -> Result<Vec<CommandJobRow>, sqlx::Error> {
        let sql = format!(
            "update command_jobs set notified_at = now() \
             where id in ( \
                 select id from command_jobs \
                 where status = 'running' and notified_at is null \
                   and started_at + make_interval(secs => wait_secs + $2::int) <= now() \
                 order by started_at \
                 for update skip locked \
                 limit $1 \
             ) \
             returning {COLUMNS}"
        );
        sqlx::query_as::<_, CommandJobRow>(&sql)
            .bind(limit)
            .bind(i32::try_from(grace_secs).unwrap_or(i32::MAX))
            .fetch_all(pool)
            .await
    }

    /// 某个线程的账本行，**新的在前**，最多 `limit` 行。
    ///
    /// 只读投影：**不改** `notified_at`。`GET /threads/{id}/commands` 会被前端
    /// 每 15s 轮询一次，若这里顺手认领，watcher 就再也回写不了终态 item。
    pub async fn list_by_thread(
        pool: &PgPool,
        thread_id: uuid::Uuid,
        limit: i64,
    ) -> Result<Vec<CommandJobRow>, sqlx::Error> {
        let sql = format!(
            "select {COLUMNS} from command_jobs \
             where thread_id = $1 \
             order by started_at desc, id desc \
             limit $2"
        );
        sqlx::query_as::<_, CommandJobRow>(&sql)
            .bind(thread_id)
            .bind(limit)
            .fetch_all(pool)
            .await
    }

    /// 按 id 取一行。带 `thread_id` 约束：详情 / stop 的归属判定在 SQL 里做，
    /// 不靠调用方"查完再比"。
    pub async fn find_in_thread(
        pool: &PgPool,
        thread_id: uuid::Uuid,
        id: uuid::Uuid,
    ) -> Result<Option<CommandJobRow>, sqlx::Error> {
        let sql = format!("select {COLUMNS} from command_jobs where id = $1 and thread_id = $2");
        sqlx::query_as::<_, CommandJobRow>(&sql)
            .bind(id)
            .bind(thread_id)
            .fetch_optional(pool)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_match_the_row_struct() {
        // 行结构与 `returning` 的列必须一一对应，否则 FromRow 在运行期才炸。
        let columns: Vec<&str> = COLUMNS.split(',').map(str::trim).collect();
        assert_eq!(
            columns,
            vec![
                "id",
                "thread_id",
                "run_id",
                "turn_id",
                "command",
                "wait_secs",
                "status",
                "exit_code",
                "stdout_tail",
                "stderr_tail",
                "started_at",
                "ended_at",
                "notified_at",
            ]
        );
    }
}

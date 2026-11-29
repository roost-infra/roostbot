//! 延迟工作队列。
//!
//! 用 Postgres 的 `FOR UPDATE SKIP LOCKED` 做认领：多 worker 并发安全，
//! 不需要单独的队列服务。租约体现在 `locked_at`：认领超时可被别的 worker 重新捡起。

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgPool};

#[derive(Debug, Clone, FromRow)]
pub struct Job {
    pub id: uuid::Uuid,
    pub kind: String,
    pub payload: Value,
    pub attempts: i32,
    /// 到期时刻（落库时间，或被 `fail` 退避重排后的新到期时刻）。
    ///
    /// 队列指标 `job_claim_latency_seconds` 用它算"落库 → 被认领"的延迟；
    /// 只是被认领这一行的元数据，不改变队列语义。
    pub run_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default)]
pub struct JobRepo;

impl JobRepo {
    pub async fn enqueue(
        pool: &PgPool,
        kind: &str,
        payload: &Value,
        run_at: Option<DateTime<Utc>>,
    ) -> Result<uuid::Uuid, sqlx::Error> {
        let id = uuid::Uuid::now_v7();
        sqlx::query(
            "insert into jobs (id, kind, payload, run_at) values ($1, $2, $3, coalesce($4, now()))",
        )
        .bind(id)
        .bind(kind)
        .bind(payload)
        .bind(run_at)
        .execute(pool)
        .await?;
        Ok(id)
    }

    /// 幂等排一条**周期**任务：该 kind 当前没有 queued/running 任务时才插入。
    ///
    /// 典型用法是 worker 启动时播种 `approval_timeout_sweep`：
    /// 多副本同时启动最多各插一条（`not exists` 不是原子的），但清扫本身幂等，
    /// 多一条链只是多几次空更新。
    pub async fn ensure_scheduled(
        pool: &PgPool,
        kind: &str,
        payload: &Value,
        run_at: Option<DateTime<Utc>>,
    ) -> Result<bool, sqlx::Error> {
        let id = uuid::Uuid::now_v7();
        let affected = sqlx::query(
            "insert into jobs (id, kind, payload, run_at) \
             select $1, $2, $3, coalesce($4, now()) \
             where not exists ( \
                 select 1 from jobs where kind = $2 and status in ('queued', 'running') \
             )",
        )
        .bind(id)
        .bind(kind)
        .bind(payload)
        .bind(run_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 认领一条到期任务。租约 60 秒：超过这个时间仍 running 的任务会被重新认领。
    pub async fn claim(
        pool: &PgPool,
        worker_id: &str,
        lease: Duration,
    ) -> Result<Option<Job>, sqlx::Error> {
        let lease_secs = lease.num_seconds().max(1);
        sqlx::query_as::<_, Job>(
            "update jobs set status = 'running', locked_at = now(), locked_by = $1, \
                 attempts = attempts + 1 \
             where id = ( \
                 select id from jobs \
                 where (status = 'queued' and run_at <= now()) \
                    or (status = 'running' and locked_at < now() - make_interval(secs => $2)) \
                 order by run_at \
                 for update skip locked \
                 limit 1 \
             ) \
             returning id, kind, payload, attempts, run_at",
        )
        .bind(worker_id)
        .bind(f64::from(i32::try_from(lease_secs).unwrap_or(i32::MAX)))
        .fetch_optional(pool)
        .await
    }

    pub async fn complete(pool: &PgPool, job_id: uuid::Uuid) -> Result<(), sqlx::Error> {
        sqlx::query("update jobs set status = 'done', locked_at = null where id = $1")
            .bind(job_id)
            .execute(pool)
            .await?;
        Ok(())
    }

    /// 失败：次数未超上限则回到队列并退避，否则进死信。
    pub async fn fail(
        pool: &PgPool,
        job_id: uuid::Uuid,
        error: &str,
        max_attempts: i32,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update jobs set \
                 status = case when attempts >= $2 then 'dead' else 'queued' end, \
                 last_error = $3, \
                 locked_at = null, \
                 run_at = now() + make_interval(secs => least(60, attempts * attempts * 5)) \
             where id = $1",
        )
        .bind(job_id)
        .bind(max_attempts)
        .bind(error)
        .execute(pool)
        .await?;
        Ok(())
    }
}

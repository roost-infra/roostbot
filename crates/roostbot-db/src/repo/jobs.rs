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
             returning id, kind, payload, attempts",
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

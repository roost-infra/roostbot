//! 定时采样（15s）：把**数据库是权威**的那几类指标拉进 Prometheus。
//!
//! | 指标 | 查询 |
//! |---|---|
//! | `db_pool_connections{state}` / `db_pool_max_connections` | `pool.size()/num_idle()/options()` |
//! | `jobs_running` / `jobs_queued` / `jobs_dead` | `select status, count(*) from jobs group by status` |
//! | `approvals_pending` | `select count(*) from approvals where status='pending'` |
//! | `inbox_pending{kind}` | `select kind, count(*) from thread_inbox where status='pending' group by kind` |
//!
//! # 为什么是轮询而不是每次变更 inc/dec
//!
//! `jobs` / `approvals` / `thread_inbox` 的真相在数据库：API 与 worker 是两个进程，
//! 多副本时更不止两个，进程内的 inc/dec 永远对不上。15 秒一次 `count(*)` 走的是
//! 部分索引（`approvals_one_pending_per_item`、`thread_inbox_pending`），成本可忽略。
//! `jobs` 表没有 status 索引（只有 `(status, run_at)`），`group by status` 会走它。
//!
//! # no-op
//!
//! telemetry 未配置时整个循环不启动（一次判断，零开销）；没有数据库时也不启动。
//! 查询失败只 `debug` 一条，**不影响服务**——可观测性不能反过来弄挂数据库。

use std::time::Duration;

use roostbot_telemetry::Telemetry;
use sqlx::PgPool;

use crate::state::AppState;

/// 采样间隔：与 observability.md §7 的"定时查询（15s）"一致。
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

/// 启动后台采样循环（幂等；未配置 telemetry / 没有数据库时直接返回）。
pub fn spawn(state: &AppState) {
    if !state.telemetry.enabled() {
        return;
    }
    let Some(pool) = state.db.clone() else {
        return;
    };
    let telemetry = state.telemetry.clone();
    tokio::spawn(async move {
        loop {
            sample_once(&pool, &telemetry).await;
            tokio::time::sleep(SAMPLE_INTERVAL).await;
        }
    });
}

/// 采样一次（拆出来是为了让"启动即采一次"与"循环"共用同一份逻辑）。
pub async fn sample_once(pool: &PgPool, telemetry: &Telemetry) {
    sample_pool(pool, telemetry);
    sample_jobs(pool, telemetry).await;
    sample_approvals(pool, telemetry).await;
    sample_inbox(pool, telemetry).await;
}

/// 连接池：`idle` + `used = size - idle`，上限来自 `options()`。
fn sample_pool(pool: &PgPool, telemetry: &Telemetry) {
    let size = u64::from(pool.size());
    let idle = u64::try_from(pool.num_idle()).unwrap_or(u64::MAX);
    let max = u64::from(pool.options().get_max_connections());
    telemetry.set_db_pool_max_connections(max);
    telemetry.set_db_pool_connections("idle", idle.min(size));
    telemetry.set_db_pool_connections("used", size.saturating_sub(idle));
}

/// `jobs` 状态 → 三个 gauge。未知状态忽略（以后加状态不该让查询报错）。
pub fn job_gauges(rows: &[(String, i64)]) -> (u64, u64, u64) {
    let mut running = 0_u64;
    let mut queued = 0_u64;
    let mut dead = 0_u64;
    for (status, count) in rows {
        let count = u64::try_from(*count).unwrap_or(0);
        match status.as_str() {
            "running" => running = running.saturating_add(count),
            "queued" => queued = queued.saturating_add(count),
            "dead" => dead = dead.saturating_add(count),
            // `done`（以及未来新增的状态）不暴露：done 会无限增长，进 Prometheus 没有意义。
            _ => {}
        }
    }
    (running, queued, dead)
}

/// `thread_inbox.kind` → `inbox_pending{kind=steer|queue}`。
///
/// `interrupt` 与 `queue` 同属"回合结束后要开新回合"，合并到 `queue`（只有两个
/// label 值，符合目录；interrupt 的细分看日志）。
pub fn inbox_gauges(rows: &[(String, i64)]) -> (u64, u64) {
    let mut steer = 0_u64;
    let mut queue = 0_u64;
    for (kind, count) in rows {
        let count = u64::try_from(*count).unwrap_or(0);
        match kind.as_str() {
            "steer" => steer = steer.saturating_add(count),
            "queue" | "interrupt" => queue = queue.saturating_add(count),
            _ => {}
        }
    }
    (steer, queue)
}

async fn sample_jobs(pool: &PgPool, telemetry: &Telemetry) {
    match sqlx::query_as::<_, (String, i64)>(
        "select status, count(*)::bigint from jobs group by status",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => {
            let (running, queued, dead) = job_gauges(&rows);
            telemetry.set_jobs(running, queued, dead);
        }
        Err(err) => tracing::debug!(error = %err, "采样 jobs 失败"),
    }
}

async fn sample_approvals(pool: &PgPool, telemetry: &Telemetry) {
    match sqlx::query_scalar::<_, i64>(
        "select count(*)::bigint from approvals where status = 'pending'",
    )
    .fetch_one(pool)
    .await
    {
        Ok(count) => telemetry.set_approvals_pending(u64::try_from(count).unwrap_or(0)),
        Err(err) => tracing::debug!(error = %err, "采样 approvals 失败"),
    }
}

async fn sample_inbox(pool: &PgPool, telemetry: &Telemetry) {
    match sqlx::query_as::<_, (String, i64)>(
        "select kind, count(*)::bigint from thread_inbox where status = 'pending' group by kind",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => {
            let (steer, queue) = inbox_gauges(&rows);
            telemetry.set_inbox_pending("steer", steer);
            telemetry.set_inbox_pending("queue", queue);
        }
        Err(err) => tracing::debug!(error = %err, "采样 thread_inbox 失败"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_rows_map_to_three_gauges_and_ignore_done() {
        let rows = vec![
            ("running".to_owned(), 2),
            ("queued".to_owned(), 5),
            ("dead".to_owned(), 1),
            ("done".to_owned(), 9_999),
            ("future_status".to_owned(), 3),
        ];
        assert_eq!(job_gauges(&rows), (2, 5, 1));
        assert_eq!(job_gauges(&[]), (0, 0, 0));
        // 负数（理论上不可能）不 panic。
        assert_eq!(job_gauges(&[("running".to_owned(), -1)]), (0, 0, 0));
    }

    #[test]
    fn inbox_interrupt_folds_into_queue() {
        let rows = vec![
            ("steer".to_owned(), 2),
            ("queue".to_owned(), 3),
            ("interrupt".to_owned(), 1),
            ("cancelled".to_owned(), 7),
        ];
        assert_eq!(inbox_gauges(&rows), (2, 4));
        assert_eq!(inbox_gauges(&[]), (0, 0));
    }
}

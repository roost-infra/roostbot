//! Worker 主循环。
//!
//! 一个进程可以跑多个并发槽；认领靠 `FOR UPDATE SKIP LOCKED`，所以起多少个都不会重复执行。
//! 真正的业务处理按 `kind` 分派。
//!
//! 目前有两个任务：
//! - `noop`：契约示例；
//! - [`APPROVAL_SWEEP_JOB`]：审批超时清扫（worker 的第一个真实任务，契约 `approvals.md` §5）。
//!
//! 超时清扫**故意不用进程内定时器**：API/worker 一重启定时器就丢，多副本还会重复。
//! 这里把"下一次"写回 `jobs` 表（`run_at = now + 30s`），数据库是唯一调度器；
//! 清扫本身用 `status = 'pending' and expires_at <= now` 做幂等，重复跑没有副作用。

use std::time::Duration;

use anyhow::Context;
use chrono::{TimeDelta, Utc};
use roostbot_core::Settings;
use roostbot_store::ApprovalStore;
use tracing_subscriber::EnvFilter;

const LEASE: TimeDelta = TimeDelta::seconds(60);
const MAX_ATTEMPTS: i32 = 5;
const CONCURRENCY: usize = 4;

/// 审批超时清扫：把过期的 pending 标成 `expired`（`decision = "timeout"`）。
const APPROVAL_SWEEP_JOB: &str = "approval_timeout_sweep";
/// 契约 §5：每 30 秒一次。
const APPROVAL_SWEEP_INTERVAL: TimeDelta = TimeDelta::seconds(30);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let settings = Settings::from_env().context("读取配置失败")?;
    init_tracing(&settings.log_filter);

    let pool = roostbot_db::connect(&settings)
        .await
        .context("连接数据库失败")?;
    roostbot_db::migrate(&pool).await.context("迁移失败")?;

    seed_approval_sweep(&pool).await?;

    let worker_id = format!("worker-{}", std::process::id());
    tracing::info!(%worker_id, concurrency = CONCURRENCY, "worker 启动");

    let mut handles = Vec::with_capacity(CONCURRENCY);
    for slot in 0..CONCURRENCY {
        let pool = pool.clone();
        let worker_id = format!("{worker_id}#{slot}");
        handles.push(tokio::spawn(async move {
            loop {
                match run_once(&pool, &worker_id).await {
                    Ok(true) => {}
                    Ok(false) => tokio::time::sleep(Duration::from_millis(500)).await,
                    Err(err) => {
                        tracing::error!(error = %err, "认领失败");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }));
    }

    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("收到 Ctrl-C，停止认领"),
        () = async {
            for handle in handles {
                let _ = handle.await;
            }
        } => {}
    }

    pool.close().await;
    Ok(())
}

/// 启动时播种一次清扫任务（幂等）：没有 queued/running 的同类任务才插。
///
/// 链条中断（比如清扫任务连续失败进了 dead）后，下一次 worker 重启会重新播种。
async fn seed_approval_sweep(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        APPROVAL_SWEEP_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种审批清扫任务失败")?;
    if inserted {
        tracing::info!(kind = APPROVAL_SWEEP_JOB, "已播种审批超时清扫任务");
    }
    Ok(())
}

/// 认领并处理一条任务。返回 `true` 表示处理过任务，可以立刻再认领。
async fn run_once(pool: &sqlx::PgPool, worker_id: &str) -> anyhow::Result<bool> {
    let Some(job) = roostbot_db::JobRepo::claim(pool, worker_id, LEASE)
        .await
        .context("认领任务失败")?
    else {
        return Ok(false);
    };

    tracing::info!(job_id = %job.id, kind = %job.kind, attempts = job.attempts, "处理任务");

    let outcome = match job.kind.as_str() {
        "noop" => {
            tracing::info!(payload = %job.payload, "noop 任务");
            Ok(())
        }
        APPROVAL_SWEEP_JOB => run_approval_sweep(pool).await,
        other => Err(format!("未注册的任务类型: {other}")),
    };

    match outcome {
        Ok(()) => roostbot_db::JobRepo::complete(pool, job.id).await?,
        Err(err) => {
            roostbot_db::JobRepo::fail(pool, job.id, &err, MAX_ATTEMPTS).await?;
            tracing::warn!(job_id = %job.id, error = %err, "任务失败，已按退避重排");
        }
    }
    Ok(true)
}

/// 清扫过期审批，并把下一次清扫排进 `jobs` 表（30 秒后）。
///
/// 失败时**不**自排下一次：`JobRepo::fail` 会把当前任务按退避重排，
/// 否则一次数据库抖动会同时留下"重试的旧任务"和"新排的任务"两条链。
async fn run_approval_sweep(pool: &sqlx::PgPool) -> Result<(), String> {
    // 数据库是权威：只按 `expires_at <= now` 标记，进程内不做超时判定。
    let store = roostbot_store::PgApprovalStore::new(pool.clone());
    let expired = store
        .expire_overdue(Utc::now())
        .await
        .map_err(|err| format!("审批超时清扫失败: {err}"))?;
    if expired > 0 {
        tracing::info!(expired, "审批超时清扫：标记为 expired");
    }

    roostbot_db::JobRepo::enqueue(
        pool,
        APPROVAL_SWEEP_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + APPROVAL_SWEEP_INTERVAL),
    )
    .await
    .map_err(|err| format!("自排下一次审批清扫失败: {err}"))?;
    Ok(())
}

fn init_tracing(filter: &str) {
    let env_filter = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .json()
        .init();
}

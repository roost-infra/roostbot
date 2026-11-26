//! Worker 主循环。
//!
//! 一个进程可以跑多个并发槽；认领靠 `FOR UPDATE SKIP LOCKED`，所以起多少个都不会重复执行。
//! 真正的业务处理按 `kind` 分派，现在只有一个 `noop` 作为契约示例。

use std::time::Duration;

use anyhow::Context;
use chrono::TimeDelta;
use roostbot_core::Settings;
use tracing_subscriber::EnvFilter;

const LEASE: TimeDelta = TimeDelta::seconds(60);
const MAX_ATTEMPTS: i32 = 5;
const CONCURRENCY: usize = 4;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let settings = Settings::from_env().context("读取配置失败")?;
    init_tracing(&settings.log_filter);

    let pool = roostbot_db::connect(&settings)
        .await
        .context("连接数据库失败")?;
    roostbot_db::migrate(&pool).await.context("迁移失败")?;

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

fn init_tracing(filter: &str) {
    let env_filter = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .json()
        .init();
}

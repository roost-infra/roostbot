//! Worker 主循环。
//!
//! 一个进程可以跑多个并发槽；认领靠 `FOR UPDATE SKIP LOCKED`，所以起多少个都不会重复执行。
//! 真正的业务处理按 `kind` 分派。
//!
//! 目前的任务：
//! - `noop`：契约示例；
//! - [`APPROVAL_SWEEP_JOB`]：审批超时清扫（契约 `approvals.md` §5）；
//! - [`AUTOMATION_SWEEP_JOB`]：认领到期的自动化（数据库 `next_run_at` + SKIP LOCKED）；
//! - [`AUTOMATION_FIRE_JOB`]：消费一次自动化触发，调 API 层的 `start_turn` 起回合；
//! - [`PRICE_MONITOR_TICK_JOB`]：价格触发监控的常驻评估器（每 30 秒一轮）；
//! - [`COMMAND_JOB_WATCH_JOB`]：交棒命令的回写（批次 10，每 5 秒一轮）；
//! - [`WAKEUP_SWEEP_JOB`]：认领到期的线程定时唤醒（`thread_wakeups.fire_at` + SKIP LOCKED）；
//! - [`WORKSPACE_MOVE_JOB`]：消费一条工作区跨电脑迁移（P2.2 阶段 2，`workspace_moves`）；
//! - [`RUN_REAPER_JOB`]：崩溃恢复清扫（issue #55，收口心跳过期的 `running` run）；
//! - [`RUN_WAKER_JOB`]：唤醒等待子代理终态的父回合（issue #81，续跑 park 的 run）。
//!
//! 两类清扫都**故意不用进程内定时器**：API/worker 一重启定时器就丢，多副本还会重复。
//! 这里把"下一次"写回 `jobs` 表，数据库是唯一调度器；清扫本身用 SQL 条件做幂等，
//! 重复跑没有副作用。自动化触发也先落 `jobs` 再消费，所以 API 重启不丢触发。

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{TimeDelta, Utc};
use roostbot_api::V2SecretBox;
use roostbot_api::gateway::{GATEWAY_URL_ENV, HttpGrantIssuer, SERVICE_TOKEN_ENV};
use roostbot_api::{AppState, AppStateBuilder};
use roostbot_billing::{
    ChargeRequest, ConsoleClient, RetryClass, RunReleaseRequest, SandboxResources,
    SandboxUsageRequest, classify_error, sandbox_usage_key,
};
use roostbot_core::{Env, Settings};
use roostbot_db::{
    NewSandboxRun, RunSettlementRepo, RunSettlementRow, SandboxRunRepo, SandboxRunRow,
};
use roostbot_store::ApprovalStore;
use roostbot_telemetry_otlp::TelemetryConfig;
use tracing::Instrument;

const LEASE: TimeDelta = TimeDelta::seconds(60);
const MAX_ATTEMPTS: i32 = 5;
const CONCURRENCY: usize = 4;

/// 审批超时清扫：把过期的 pending 标成 `expired`（`decision = "timeout"`）。
const APPROVAL_SWEEP_JOB: &str = "approval_timeout_sweep";
/// 契约 §5：每 30 秒一次。
const APPROVAL_SWEEP_INTERVAL: TimeDelta = TimeDelta::seconds(30);

/// 自动化到期认领：每 5 秒扫一次（cron 的最小粒度是分钟，5 秒足够准）。
const AUTOMATION_SWEEP_JOB: &str = "automation_sweep";
const AUTOMATION_SWEEP_INTERVAL: TimeDelta = TimeDelta::seconds(5);
/// 一次清扫最多认领多少条，避免一批积压把单个 worker 卡太久。
const AUTOMATION_SWEEP_BATCH: usize = 50;
/// 消费一条 `automation_fire`（实际起回合的能力在 `roostbot_api`）。
const AUTOMATION_FIRE_JOB: &str = roostbot_db::AUTOMATION_FIRE_JOB;
/// 线程忙时，下一次轮询等待的间隔（dsalpha `_WAIT_POLL_SECONDS`）。
const AUTOMATION_WAIT_POLL: TimeDelta = TimeDelta::seconds(5);

/// 价格触发监控：没有 `next_run_at` 可认领，靠自排的常驻评估器每 30 秒跑一轮。
/// 与 `command_job_watch` 同一套"失败不双排"约定（失败交给 `JobRepo::fail` 退避）。
const PRICE_MONITOR_TICK_JOB: &str = "price_monitor_tick";
/// 30 秒：与 dsalpha 的 `_POLL_INTERVAL` 一致；快照 TTL 是 5 秒，一轮一份新行情。
const PRICE_MONITOR_TICK_INTERVAL: TimeDelta = TimeDelta::seconds(30);

/// 批次 10：交棒命令的回写。`run_command` 超过等待上限时把命令交给 `command_jobs`，
/// 这里每 5 秒把已结束的行回写成 thread 的一个 `command_output` item。
const COMMAND_JOB_WATCH_JOB: &str = "command_job_watch";
/// 5 秒：与自动化清扫同一个粒度；回写晚 5 秒对用户没有感知。
const COMMAND_JOB_WATCH_INTERVAL: TimeDelta = TimeDelta::seconds(5);

/// P2.2 阶段 2：工作区跨电脑迁移。端点只接单，搬运在这里。
const WORKSPACE_MOVE_JOB: &str = roostbot_api::workspace_move::JOB_KIND;

/// Workflow run（#180）：API 只落账本 + 入队，DAG 由 worker 执行。
const WORKFLOW_RUN_JOB: &str = roostbot_api::workflow_service::WORKFLOW_RUN_JOB;

/// 线程定时唤醒到期认领：每 5 秒扫一次（与自动化清扫同频）。
const WAKEUP_SWEEP_JOB: &str = "wakeup_sweep";
const WAKEUP_SWEEP_INTERVAL: TimeDelta = TimeDelta::seconds(5);
/// 单次最多认领多少条唤醒。
const WAKEUP_SWEEP_BATCH: usize = 50;

/// 崩溃恢复清扫（issue #55）：把心跳过期的 `running` run 收口成 failed
/// （`error='interrupted'`）并补一条历史 item。
///
/// 每 60 秒一轮：租约默认 900s，晚 1 分钟收口对用户没有感知。清扫失败也自排
/// 下一次（只 `error!`，见 [`run_run_reaper`]）：这条 job 是单链，走
/// `JobRepo::fail` 五次后进 dead，必须重启才重播种（issue #90）。
const RUN_REAPER_JOB: &str = "run_reaper";
const RUN_REAPER_INTERVAL: TimeDelta = TimeDelta::seconds(60);

/// issue #81：park 的父回合等待子代理终态，子 run 收口后由这里唤醒（起续跑回合）。
///
/// 与 `run_reaper` 同一条链路分开：清扫负责"子 run 死了"，waker 负责"父 run
/// 该醒了"；同进程的 watcher / park 定时器会先尽力唤醒，这一条是多进程与崩溃
/// 恢复的兜底。5 秒一拍：唤醒延迟对用户是一个"思考中"的停顿，不是交互卡顿。
const RUN_WAKER_JOB: &str = "run_waker";
const RUN_WAKER_INTERVAL: TimeDelta = TimeDelta::seconds(5);

/// issue #231：沙箱关闭后的用量上报。每轮只由拿到这条 job 的 worker 执行；
/// 行级再用 `for update skip locked` + 租约做 CAS，多副本也不会重复上报。
const SANDBOX_USAGE_REPORT_JOB: &str = "sandbox_usage_report";
const SANDBOX_USAGE_REPORT_INTERVAL: TimeDelta = TimeDelta::seconds(30);
const SANDBOX_USAGE_REPORT_BATCH: i64 = 50;

/// issue #231：release / charge 失败（Console 不可达）后的 settle_pending 重试。
const RUN_SETTLEMENT_JOB: &str = "run_settlement_retry";
const RUN_SETTLEMENT_INTERVAL: TimeDelta = TimeDelta::seconds(30);
const RUN_SETTLEMENT_BATCH: i64 = 50;

/// 账单行的认领租约：处理一批最多几十秒，60 秒足够；超时后别的 worker 可重认领。
const BILLING_CLAIM_LEASE_SECONDS: i32 = 60;
/// 可重试失败的最大退避（秒）。5s 起步翻倍，封顶 5 分钟。
const BILLING_MAX_BACKOFF_SECONDS: i64 = 300;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    let settings = Settings::from_env().context("读取配置失败")?;
    // 与 API 同一套 no-op 语义；worker 的指标端口是 9093（见 observability.md）。
    let telemetry = roostbot_telemetry_otlp::init(&TelemetryConfig::from_env("roostbot-worker"))
        .context("初始化 telemetry 失败")?;
    init_tracing(&settings.log_filter, &telemetry);
    // 与 API 同一套失败语义：非 dev 缺 `ROOSTBOT_VAULT_KEY` → 启动失败。
    let secrets = V2SecretBox::from_env(settings.env)
        .context("初始化 vault 加密失败（ROOSTBOT_VAULT_KEY）")?;

    let pool = roostbot_db::connect(&settings)
        .await
        .context("连接数据库失败")?;
    roostbot_db::migrate(&pool).await.context("迁移失败")?;

    seed_approval_sweep(&pool).await?;
    seed_automation_sweep(&pool).await?;
    seed_price_monitor_tick(&pool).await?;
    seed_command_job_watch(&pool).await?;
    seed_wakeup_sweep(&pool).await?;
    seed_run_reaper(&pool).await?;
    seed_run_waker(&pool).await?;
    seed_sandbox_usage_report(&pool).await?;
    seed_run_settlement(&pool).await?;

    // 网关（ADR 0023）：worker 起回合（`automation_fire` / 唤醒的 `start_turn`）
    // 与 API 走**同一条** grant 申请路径，所以接线与失败语义也必须一致——
    // worker 少一根线，非 dev 的每一次自动化触发都会 503 `gateway_unconfigured`。
    let gateway = gateway_from_env(settings.env)?;

    // worker 与 API 共用同一套起回合能力（`roostbot_api::turn`）：
    // 自动化触发不能自己复制一份准入 / 落库逻辑。
    let mut builder = AppState::builder(settings.clone(), Some(pool.clone()))
        .with_telemetry(telemetry.telemetry())
        .with_secret_box(Arc::new(secrets))
        // 与 server 一致：真实模型工厂由装配根注入（worker 也起回合）。
        .with_model_factory(roostbot_assembly::provider_model_factory());
    // #231：配置了 Console 才启用 release / 沙箱上报 / charge；未配置保持惰性。
    let billing = ConsoleClient::from_env().context("读取 Console 计费配置失败")?;
    if billing.is_configured() {
        builder = builder.with_billing_backend(Arc::new(billing));
    }
    builder = with_gateway(builder, gateway);
    // 沙箱 / 桌面：装配根注入（与 `apps/server` 同一套；原来靠 api 里的
    // `SandboxChoice::FromEnv` 兜底，那个兜底已经删掉——控制面不构造实现）。
    if let Some(provider) = roostbot_assembly::sandbox_provider() {
        builder = builder.with_sandbox_provider(provider);
    }
    if let Some(runtime) = roostbot_assembly::desktop_runtime() {
        builder = builder.with_desktop_runtime(runtime);
    }
    let state = builder.build();
    // pack 装配是**建状态之后的第一件事**：后面的 job 播种、自动化触发都可能起回合，
    // 而回合的工具面按 `state.tool_packs()` 建。与 `apps/server` 共用同一份装配。
    roostbot_assembly::install_tool_packs(&state);
    // jobs / approvals / inbox / 连接池的 15s 采样（worker 也开：两个进程各报一份，
    // 进程级 gauge 本来就该按实例区分）。
    roostbot_api::telemetry_sampler::spawn(&state);

    // worker 启动时先结算上一个进程留下的未结算执行（心跳超时 → interrupted），
    // 避免它们永远停在 pending/waiting。
    match state
        .stores
        .automations
        .settle_abandoned(Utc::now(), roostbot_store::ABANDONED_AFTER)
        .await
    {
        Ok(settled) if !settled.is_empty() => {
            tracing::warn!(
                count = settled.len(),
                "启动清扫：未结算的自动化执行标 interrupted"
            );
        }
        Ok(_) => {}
        Err(err) => tracing::error!(error = %err, "启动清扫自动化执行失败"),
    }

    // 启动清扫：上一个进程崩在回合中途留下的 `running` run（租约已过期）。
    // 与定时 `run_reaper` 同一份实现，这里只是"重启一次立刻生效"，不必等第一轮。
    let lease = roostbot_api::run_lease::RunLease::from_env();
    match roostbot_api::run_lease::reap_stale(&state, Utc::now(), lease.lease()).await {
        Ok(reaped) if !reaped.is_empty() => {
            tracing::warn!(count = reaped.len(), "启动清扫：收口心跳过期的 running run");
        }
        Ok(_) => {}
        Err(err) => tracing::error!(error = %err, "启动清扫 runs 失败"),
    }
    // issue #81：清扫可能刚把某个子 run 收口成 failed，等待它的父回合因此
    // 变成可唤醒。启动时立刻唤醒一次，不必等第一轮 `run_waker`。
    match roostbot_api::run_waits::wake_ready_waits(&state, Utc::now(), "worker-startup").await {
        Ok(0) => {}
        Ok(woken) => tracing::info!(woken, "启动唤醒：已续跑等待子代理的父回合"),
        Err(err) => tracing::error!(error = %err, "启动唤醒 run_waits 失败（run_waker 会重试）"),
    }

    let worker_id = format!("worker-{}", std::process::id());
    tracing::info!(%worker_id, concurrency = CONCURRENCY, "worker 启动");

    let mut handles = Vec::with_capacity(CONCURRENCY);
    for slot in 0..CONCURRENCY {
        let state = state.clone();
        let worker_id = format!("{worker_id}#{slot}");
        handles.push(tokio::spawn(async move {
            loop {
                // 槽位占用：领取任务前 +1，任务（或失败退避）结束 -1。
                state.telemetry.worker_slot_inc();
                let result = run_once(&state, &worker_id).await;
                state.telemetry.worker_slot_dec();
                match result {
                    Ok(true) => {}
                    Ok(false) => tokio::time::sleep(Duration::from_millis(500)).await,
                    Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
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
    if let Err(err) = telemetry.shutdown() {
        tracing::warn!(error = %err, "telemetry 关停失败");
    }
    Ok(())
}

/// 网关接线（`apps/server` 的同一套语义，见 `HttpGrantIssuer` 的模块文档）。
///
/// - 非 dev 缺 `ROOSTBOT_GATEWAY_URL` → **启动失败**：没有网关就没有 grant，
///   起回合一律 503，带病启动只会把配置错误推迟到第一次自动化触发；
/// - 只配 URL 没配服务令牌 → 配置错误（`from_values` 拒绝，不静默不带令牌）；
/// - dev 缺配置 → `Ok(None)`，回合路径走进程内 vault 发布。
fn gateway_from_env(env: Env) -> anyhow::Result<Option<HttpGrantIssuer>> {
    gateway_config(
        std::env::var(GATEWAY_URL_ENV).ok().as_deref(),
        std::env::var(SERVICE_TOKEN_ENV).ok().as_deref(),
        env,
    )
}

/// [`gateway_from_env`] 的纯函数核心（测试不碰进程环境）。
fn gateway_config(
    base_url: Option<&str>,
    service_token: Option<&str>,
    env: Env,
) -> anyhow::Result<Option<HttpGrantIssuer>> {
    let issuer = HttpGrantIssuer::from_values(base_url, service_token)
        .context("解析 ROOSTBOT_GATEWAY_URL / ROOSTBOT_SERVICE_TOKEN 失败")?;
    if issuer.is_none() && !env.is_dev() {
        anyhow::bail!("非 dev 环境必须配置 ROOSTBOT_GATEWAY_URL（起回合需要网关签发 grant）");
    }
    Ok(issuer)
}

/// 把启动时校验过的网关配置挂到状态上。
///
/// **唯一接线点**：`main` 与测试都走这里，否则"worker 带 issuer"只靠一句注释
/// 保证——`automation_fire` / 唤醒的回合会在非 dev 静默回退成 503。
fn with_gateway(builder: AppStateBuilder, gateway: Option<HttpGrantIssuer>) -> AppStateBuilder {
    let Some(issuer) = gateway else {
        tracing::warn!(
            "未配置 {GATEWAY_URL_ENV}（dev）：worker 起回合用进程内 vault 发布，不签发 grant"
        );
        return builder;
    };
    tracing::info!(
        base_url = issuer.base_url(),
        "网关已配置：worker 起回合时同样申请短时 grant"
    );
    builder.with_grant_issuer(Arc::new(issuer))
}

/// 启动时播种一次交棒命令的回写任务（幂等）。
async fn seed_command_job_watch(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        COMMAND_JOB_WATCH_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种命令回写任务失败")?;
    if inserted {
        tracing::info!(kind = COMMAND_JOB_WATCH_JOB, "已播种交棒命令回写任务");
    }
    Ok(())
}

/// 启动时播种一次价格触发监控任务（幂等）。
async fn seed_price_monitor_tick(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        PRICE_MONITOR_TICK_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种价格监控任务失败")?;
    if inserted {
        tracing::info!(kind = PRICE_MONITOR_TICK_JOB, "已播种价格监控任务");
    }
    Ok(())
}

/// 启动时播种一次线程唤醒清扫任务（幂等）。
async fn seed_wakeup_sweep(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        WAKEUP_SWEEP_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种唤醒清扫任务失败")?;
    if inserted {
        tracing::info!(kind = WAKEUP_SWEEP_JOB, "已播种线程唤醒清扫任务");
    }
    Ok(())
}

/// 启动时播种一次自动化清扫任务（幂等）。
async fn seed_automation_sweep(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        AUTOMATION_SWEEP_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种自动化清扫任务失败")?;
    if inserted {
        tracing::info!(kind = AUTOMATION_SWEEP_JOB, "已播种自动化清扫任务");
    }
    Ok(())
}

/// 启动时播种一次崩溃恢复清扫任务（幂等）。
///
/// 没有 queued/running 的 `run_reaper` 才插入。清扫失败不再把这条链送进 dead
/// （见 [`run_run_reaper`]）；这里仍覆盖"表是空的 / 自排连续失败进了 dead"的重启。
/// 主动清扫同时也在 worker 启动时跑一次（见 `main`），这里保证"之后每 60 秒一次"。
async fn seed_run_reaper(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted =
        roostbot_db::JobRepo::ensure_scheduled(pool, RUN_REAPER_JOB, &serde_json::json!({}), None)
            .await
            .context("播种 runs 清扫任务失败")?;
    if inserted {
        tracing::info!(kind = RUN_REAPER_JOB, "已播种 runs 崩溃恢复清扫任务");
    }
    Ok(())
}

/// 启动时播种一次沙箱用量上报任务（幂等）。
async fn seed_sandbox_usage_report(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        SANDBOX_USAGE_REPORT_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种沙箱用量上报任务失败")?;
    if inserted {
        tracing::info!(kind = SANDBOX_USAGE_REPORT_JOB, "已播种沙箱用量上报任务");
    }
    Ok(())
}

/// 启动时播种一次 settle_pending 重试任务（幂等）。
async fn seed_run_settlement(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted = roostbot_db::JobRepo::ensure_scheduled(
        pool,
        RUN_SETTLEMENT_JOB,
        &serde_json::json!({}),
        None,
    )
    .await
    .context("播种回合结算重试任务失败")?;
    if inserted {
        tracing::info!(kind = RUN_SETTLEMENT_JOB, "已播种回合结算重试任务");
    }
    Ok(())
}

/// 启动时播种一次 `run_waker`（issue #81）：没有 queued/running 的同类任务才插。
async fn seed_run_waker(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let inserted =
        roostbot_db::JobRepo::ensure_scheduled(pool, RUN_WAKER_JOB, &serde_json::json!({}), None)
            .await
            .context("播种 run_waker 任务失败")?;
    if inserted {
        tracing::info!(kind = RUN_WAKER_JOB, "已播种 run_waker 任务");
    }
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
async fn run_once(state: &AppState, worker_id: &str) -> anyhow::Result<bool> {
    let pool = state
        .db
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("worker 需要 DATABASE_URL"))
        .inspect_err(|err| tracing::error!(error = %err, "认领失败"))?;
    let Some(job) = roostbot_db::JobRepo::claim(pool, worker_id, LEASE)
        .await
        .context("认领任务失败")
        .inspect_err(|err| tracing::error!(error = %err, "认领失败"))?
    else {
        return Ok(false);
    };

    // 队列指标（§7）——**job id 绝不进 metric label**（基数红线）：
    // - `job_claim_latency_seconds`：`run_at`（落库 / 退避重排的到期时刻）→ 认领时刻；
    // - `job_attempts_total`：每次认领 +1（数据库在同一 CAS 里 `attempts + 1`，
    //   所以 `job.attempts` 就是这次是第几次尝试，含重试）。
    let claimed_at = Utc::now();
    state
        .telemetry
        .job_claim_latency(claim_latency_seconds(job.run_at, claimed_at));
    state.telemetry.job_attempt();

    tracing::info!(job_id = %job.id, kind = %job.kind, attempts = job.attempts, "处理任务");
    // 任务处理的业务 span：`job_id` 只进 span 字段（查 trace / 日志用），不进指标。
    let job_span = tracing::info_span!(
        "job",
        job_id = %job.id,
        kind = %job.kind,
        attempt = job.attempts,
    );
    // 处理、结果落库与日志共享 span，便于关联到同一次任务尝试。
    async {
        let result = match process_job(state, pool, worker_id, &job).await {
            Ok(()) => roostbot_db::JobRepo::complete(pool, job.id)
                .await
                .map(|()| tracing::debug!("任务已完成")),
            Err(err) => roostbot_db::JobRepo::fail(pool, job.id, &err, MAX_ATTEMPTS)
                .await
                .map(|()| tracing::warn!(job_id = %job.id, error = %err, "任务失败，已按退避重排")),
        };
        result.inspect_err(|err| tracing::error!(error = %err, "写入任务结果失败"))?;
        Ok(true)
    }
    .instrument(job_span)
    .await
}

/// 按 `kind` 分派一条已认领的任务（在 `job` span 里跑）。
async fn process_job(
    state: &AppState,
    pool: &sqlx::PgPool,
    worker_id: &str,
    job: &roostbot_db::Job,
) -> Result<(), String> {
    match job.kind.as_str() {
        "noop" => {
            tracing::info!(payload = %job.payload, "noop 任务");
            Ok(())
        }
        APPROVAL_SWEEP_JOB => run_approval_sweep(pool).await,
        AUTOMATION_SWEEP_JOB => run_automation_sweep(state, pool).await,
        // A 批给 run_automation_fire 加了 pool（结算/重排要用），B 批加了 tick：
        // 两侧都保留（冲突只因同一行被两边改）。
        AUTOMATION_FIRE_JOB => run_automation_fire(state, pool, &job.payload).await,
        PRICE_MONITOR_TICK_JOB => run_price_monitor_tick(state, pool).await,
        COMMAND_JOB_WATCH_JOB => run_command_job_watch(state, pool).await,
        WAKEUP_SWEEP_JOB => run_wakeup_sweep(state, pool).await,
        WORKSPACE_MOVE_JOB => run_workspace_move(state, &job.payload).await,
        WORKFLOW_RUN_JOB => run_workflow_run(state, &job.payload).await,
        RUN_REAPER_JOB => run_run_reaper(state, pool).await,
        RUN_WAKER_JOB => run_run_waker(state, pool, worker_id).await,
        SANDBOX_USAGE_REPORT_JOB => run_sandbox_usage_report(state, pool).await,
        RUN_SETTLEMENT_JOB => run_run_settlement(state, pool).await,
        other => Err(format!("未注册的任务类型: {other}")),
    }
}

/// `run_at` → 认领时刻的延迟（秒）。时钟回拨 / 负数（`run_at` 在未来，理论上不该
/// 发生：`claim` 只取 `run_at <= now()`）→ 0，不记负延迟。
#[allow(clippy::cast_precision_loss)] // 毫秒数在 f64 精确范围内
fn claim_latency_seconds(run_at: chrono::DateTime<Utc>, claimed_at: chrono::DateTime<Utc>) -> f64 {
    let ms = (claimed_at - run_at).num_milliseconds().max(0);
    ms as f64 / 1_000.0
}

/// 消费一条工作区迁移。
///
/// 真正的幂等/租约在 [`roostbot_api::workspace_move::run`] 里（move 行的 CAS）；
/// 这里只把 payload 解成 id。返回 `Err` = 存储故障，让 job 退避重试。
async fn run_workspace_move(state: &AppState, payload: &serde_json::Value) -> Result<(), String> {
    let raw = payload
        .get("move_id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "workspace_move payload 缺 move_id".to_owned())?;
    let move_id: uuid::Uuid = raw
        .parse()
        .map_err(|_| format!("move_id 不是合法 UUID: {raw}"))?;
    roostbot_api::workspace_move::run(state, move_id).await
}

/// 消费一条 workflow run：真正的 DAG 执行在 [`roostbot_api::workflow_runner`]。
async fn run_workflow_run(state: &AppState, payload: &serde_json::Value) -> Result<(), String> {
    let run_id = roostbot_api::workflow_runner::run_id_from_payload(payload)?;
    roostbot_api::workflow_runner::run(state, run_id).await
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

/// 认领到期自动化，并把下一次清扫排进 `jobs` 表。
///
/// `claim_due` 在**同一个数据库事务**里推进 `next_run_at`、插执行记录、排
/// `automation_fire`——多 worker 并发扫时靠 `for update skip locked` 保证
/// 同一条只被一个人拿到。这里不再重复入队。
async fn run_automation_sweep(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    // 每一轮也顺手清扫心跳超时的执行：worker 崩在等待中间时，下一次重启
    // （或同进程下一轮）把它结算成 interrupted。
    match state
        .stores
        .automations
        .settle_abandoned(Utc::now(), roostbot_store::ABANDONED_AFTER)
        .await
    {
        Ok(settled) if !settled.is_empty() => {
            tracing::warn!(
                count = settled.len(),
                "清扫：未结算的自动化执行标 interrupted"
            );
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "清扫自动化执行失败"),
    }

    let claimed = state
        .stores
        .automations
        .claim_due(Utc::now(), AUTOMATION_SWEEP_BATCH)
        .await
        .map_err(|err| format!("自动化到期认领失败: {err}"))?;
    if !claimed.is_empty() {
        tracing::info!(count = claimed.len(), "自动化调度：已认领到期任务");
    }

    roostbot_db::JobRepo::enqueue(
        pool,
        AUTOMATION_SWEEP_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + AUTOMATION_SWEEP_INTERVAL),
    )
    .await
    .map_err(|err| format!("自排下一次自动化清扫失败: {err}"))?;
    Ok(())
}

/// 跑一轮价格触发监控，并把下一轮排进 `jobs` 表（30 秒后）。
///
/// 评估失败（上游不可用 / 存储缺列）由 [`roostbot_api::price_monitor::tick`] 在
/// 内部消化成"本轮跳过"，这里仍是 `Ok`：价格监控是常驻评估器，不该因为一次行情
/// 抖动进 job 退避。真返回 `Err` 只可能是不可恢复错误——此时**不**自排，交给
/// `JobRepo::fail` 按退避重排当前任务（与 `command_job_watch` 同一约定，避免双链）。
async fn run_price_monitor_tick(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let summary = roostbot_api::price_monitor::tick(state).await?;
    if summary.triggered > 0 || summary.invalid > 0 || summary.fire_failed > 0 {
        tracing::info!(
            candidates = summary.candidates,
            evaluated = summary.evaluated,
            triggered = summary.triggered,
            invalid = summary.invalid,
            no_quote = summary.no_quote,
            fire_failed = summary.fire_failed,
            skipped = ?summary.skipped,
            "价格监控：本轮完成"
        );
    }

    roostbot_db::JobRepo::enqueue(
        pool,
        PRICE_MONITOR_TICK_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + PRICE_MONITOR_TICK_INTERVAL),
    )
    .await
    .map_err(|err| format!("自排下一次价格监控失败: {err}"))?;
    Ok(())
}

/// 认领到期唤醒并起回合，然后把下一次清扫排进 `jobs` 表（5 秒后）。
///
/// 认领（含置 `fired`）在 store 的 `for update skip locked` 里完成；
/// 起回合失败只记日志，不回滚成 `pending`——否则线程忙的时候会每 5 秒重烧一次。
async fn run_wakeup_sweep(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let fired = roostbot_api::thread_lifecycle::sweep_wakeups(state, WAKEUP_SWEEP_BATCH).await?;
    if fired > 0 {
        tracing::info!(fired, "唤醒调度：已起回合");
    }

    roostbot_db::JobRepo::enqueue(
        pool,
        WAKEUP_SWEEP_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + WAKEUP_SWEEP_INTERVAL),
    )
    .await
    .map_err(|err| format!("自排下一次唤醒清扫失败: {err}"))?;
    Ok(())
}

/// 跑一轮崩溃恢复清扫，然后把下一次排进 `jobs` 表（60 秒后）。
///
/// 条件 UPDATE 本身就是幂等 / 多副本安全的（见 `RunRepo::reap_stale`），
/// 所以这里不需要 `for update skip locked`：多个 worker 同时跑最多是"另一个人
/// 先扫走了，我拿到 0 行"。
///
/// 清扫失败也自排下一次，并且本轮返回 `Ok`：返回 `Err` 会走 `JobRepo::fail`，
/// 五次后唯一的 `run_reaper` 进 dead，`claim` 不再捡它，必须重启才由
/// [`seed_run_reaper`] 重播种。自排本身失败才把错误交回去——当前任务按退避重试，
/// 不另插一条后继，避免双链。
async fn run_run_reaper(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let lease = roostbot_api::run_lease::RunLease::from_env();
    let cleanup = roostbot_api::run_lease::reap_stale(state, Utc::now(), lease.lease())
        .await
        .map(|reaped| reaped.len())
        .map_err(|err| err.to_string());
    reap_and_reschedule(cleanup, async {
        roostbot_db::JobRepo::enqueue(
            pool,
            RUN_REAPER_JOB,
            &serde_json::json!({}),
            Some(Utc::now() + RUN_REAPER_INTERVAL),
        )
        .await
        .map(|_| ())
        .map_err(|err| format!("自排下一次 runs 清扫失败: {err}"))
    })
    .await
}

/// 唤醒等待子代理终态的父回合（issue #81），然后自排下一次（5 秒后）。
///
/// 认领是数据库里的条件 UPDATE，多 worker 并发跑不会重复起回合。唤醒失败
/// （线程忙 / 数据库抖动）只 `error!` 并照常自排：`run_wait` 行仍在 `ready`，
/// 下一轮会再试。自排本身失败才把错误交回去（与 `run_reaper` 同一约定）。
async fn run_run_waker(
    state: &AppState,
    pool: &sqlx::PgPool,
    worker_id: &str,
) -> Result<(), String> {
    let result = roostbot_api::run_waits::wake_ready_waits(state, Utc::now(), worker_id)
        .await
        .map_err(|err| err.to_string());
    match result {
        Ok(0) => {}
        Ok(woken) => tracing::info!(woken, "run_waker：已续跑等待子代理的父回合"),
        Err(err) => tracing::error!(error = %err, "run_waker 唤醒失败，仍自排下一次"),
    }
    roostbot_db::JobRepo::enqueue(
        pool,
        RUN_WAKER_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + RUN_WAKER_INTERVAL),
    )
    .await
    .map(|_| ())
    .map_err(|err| format!("自排下一次 run_waker 失败: {err}"))
}

/// 记一轮清扫的结果，然后**一定**等 `enqueue` 完成。
///
/// 清扫失败只 `error!`，不变成这个函数的 `Err`（见 [`run_run_reaper`]）。
/// 自排失败才返回 `Err`。
async fn reap_and_reschedule(
    cleanup: Result<usize, String>,
    enqueue: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    match cleanup {
        Ok(0) => {}
        Ok(count) => {
            tracing::info!(count, "runs 清扫：已收口过期的 running run");
        }
        Err(err) => {
            tracing::error!(error = %err, "清扫过期的 running run 失败，仍自排下一次");
        }
    }
    enqueue.await
}

/// 消费一次自动化触发：调 API 层的执行器起回合。
///
/// 业务失败（线程忙、模型不可用…）已经由执行器写进执行记录并累计熔断计数，
/// 这里返回 `Ok` 让 job 完成——不要靠 job 重试把同一分钟烧穿。
/// 只有存储/解析错误才返回 `Err`，交给 `JobRepo::fail` 退避重试。
async fn run_automation_fire(
    state: &AppState,
    pool: &sqlx::PgPool,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let fire: roostbot_store::AutomationFireJob = serde_json::from_value(payload.clone())
        .map_err(|err| format!("automation_fire 载荷非法: {err}"))?;
    let outcome = roostbot_api::automations::execute_fire(
        state,
        fire.automation_id,
        Some(fire.execution_id),
        fire.manual,
    )
    .await
    .map_err(|err| format!("自动化触发失败: {err}"))?;
    // 线程忙：执行记录已经是 waiting，把同一条 fire 再排一次（5 秒后）。
    // 不用 job 的失败退避——waiting 不是失败，退避会让排队越来越慢。
    if matches!(
        outcome,
        roostbot_api::automations::FireOutcome::Waiting { .. }
    ) {
        roostbot_db::JobRepo::enqueue(
            pool,
            AUTOMATION_FIRE_JOB,
            payload,
            Some(Utc::now() + AUTOMATION_WAIT_POLL),
        )
        .await
        .map_err(|err| format!("重排等待中的自动化触发失败: {err}"))?;
    }
    tracing::info!(
        automation_id = %fire.automation_id,
        execution_id = %fire.execution_id,
        ?outcome,
        "自动化触发处理完毕"
    );
    Ok(())
}

/// 回写一轮交棒命令的输出，并把下一次回写排进 `jobs` 表（5 秒后）。
///
/// 失败时**不**自排：`JobRepo::fail` 会按退避重排当前任务，否则一次数据库抖动
/// 会同时留下"重试的旧任务"和"新排的任务"两条链（与审批清扫同一套约定）。
async fn run_command_job_watch(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let Some(jobs) = state.command_jobs.as_ref() else {
        // worker 一定有数据库，理论上到不了这里；真到了也要让链条继续走。
        tracing::warn!("没有 command_jobs 账本（数据库缺失？），跳过本轮回写");
        roostbot_db::JobRepo::enqueue(
            pool,
            COMMAND_JOB_WATCH_JOB,
            &serde_json::json!({}),
            Some(Utc::now() + COMMAND_JOB_WATCH_INTERVAL),
        )
        .await
        .map_err(|err| format!("自排下一次命令回写失败: {err}"))?;
        return Ok(());
    };

    let summary =
        roostbot_api::command_jobs::watch_once(jobs.as_ref(), state.stores.thread.as_ref())
            .await
            .map_err(|err| format!("回写交棒命令失败: {err}"))?;
    if summary.finished > 0 || summary.still_running > 0 {
        tracing::info!(
            finished = summary.finished,
            still_running = summary.still_running,
            skipped = summary.skipped,
            "交棒命令回写"
        );
    }

    roostbot_db::JobRepo::enqueue(
        pool,
        COMMAND_JOB_WATCH_JOB,
        &serde_json::json!({}),
        Some(Utc::now() + COMMAND_JOB_WATCH_INTERVAL),
    )
    .await
    .map_err(|err| format!("自排下一次命令回写失败: {err}"))?;
    Ok(())
}

/// #231 review：把 `sandbox_close_intents` 里的关闭事实补写成 `sandbox_runs`。
///
/// 补写与删除都幂等（事实行主键冲突忽略；删除返回 false 也无害），因此不需要
/// 租约——多个 worker 同时处理同一批只是重复一次 `on conflict do nothing`。
/// 补写失败（数据库暂时不可用）时不删除意图，下一轮继续；这条恢复路径不会因为
/// 任务重试次数耗尽而丢账单。
async fn drain_sandbox_close_intents(pool: &sqlx::PgPool) {
    const CLOSE_INTENT_BATCH: i64 = 100;
    let intents = match SandboxRunRepo::list_close_intents(pool, CLOSE_INTENT_BATCH).await {
        Ok(intents) => intents,
        Err(err) => {
            tracing::error!(error = %err, "读取沙箱关闭意图失败（下一轮重试）");
            return;
        }
    };
    for intent in intents {
        let run = NewSandboxRun::from(&intent);
        match SandboxRunRepo::insert_closed(pool, &run).await {
            Ok(_) => {
                if let Err(err) = SandboxRunRepo::delete_close_intent(pool, &run).await {
                    tracing::warn!(
                        sandbox = %run.sandbox_id,
                        error = %err,
                        "关闭意图已补写但删除失败（下一轮幂等重试）"
                    );
                }
            }
            Err(err) => tracing::error!(
                sandbox = %run.sandbox_id,
                provider = %run.provider,
                started_at = %run.started_at,
                error = %err,
                "关闭意图补写失败，保留意图等下一轮"
            ),
        }
    }
}

/// #231：上报一轮已关闭沙箱的用量，并把下一轮排进 `jobs` 表（30 秒后）。
///
/// 单条失败按 [`RetryClass`] 落库：
/// - `Retryable`（网络 / 5xx / 401/402/403/404）：保留 `reported_at = null`，退避重试；
/// - `Permanent`（其余 4xx）：`reported_at = now()` + `report_error`（settled + error）；
/// - `AlreadySettled`（409）：按已上报处理。
///
/// 上报成功但落库失败时只记日志：租约过期后会再上报，Console 用同一幂等键去重。
async fn run_sandbox_usage_report(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    // #231 review：先把“关闭意图”补写成事实行。事实行写入失败（或 API 进程在
    // provider.stop 之后退出）时，意图是唯一的重试依据；它不依赖 Console 配置，
    // 所以放在 billing 分支之前。
    drain_sandbox_close_intents(pool).await;
    let Some(billing) = state.billing.clone() else {
        // 未配置 Console：链条照常自排，配置后无需重启 worker。
        return reschedule_billing(
            pool,
            SANDBOX_USAGE_REPORT_JOB,
            SANDBOX_USAGE_REPORT_INTERVAL,
        )
        .await;
    };
    // #231 review：认领失败不能让 `?` 跳过末尾的 `reschedule_billing`——那会让
    // 本任务的链在 5 次失败后进入 dead，即使计费表恢复也不再上报。认领失败只
    // 记错误、本轮按空批处理，下一轮照常排。
    let claimed = match SandboxRunRepo::claim_due(
        pool,
        SANDBOX_USAGE_REPORT_BATCH,
        BILLING_CLAIM_LEASE_SECONDS,
    )
    .await
    {
        Ok(claimed) => claimed,
        Err(err) => {
            tracing::error!(error = %err, "认领沙箱用量失败，本轮跳过（仍自排下一轮）");
            Vec::new()
        }
    };
    if !claimed.is_empty() {
        tracing::info!(count = claimed.len(), "沙箱用量上报：本轮认领");
    }
    for row in claimed {
        let request = sandbox_usage_request(&row);
        let outcome = match billing.report_sandbox_usage(&request).await {
            Ok(()) => {
                match SandboxRunRepo::mark_reported(
                    pool,
                    &row.provider,
                    &row.sandbox_id,
                    row.started_at,
                )
                .await
                {
                    Ok(_) => "ok",
                    Err(err) => {
                        tracing::error!(
                            sandbox = %row.sandbox_id,
                            error = %err,
                            "沙箱用量已上报但落库失败（租约过期后会再报，幂等键防重复扣）"
                        );
                        "error"
                    }
                }
            }
            Err(error) => match classify_error(&error) {
                RetryClass::AlreadySettled => {
                    let _ = SandboxRunRepo::mark_reported(
                        pool,
                        &row.provider,
                        &row.sandbox_id,
                        row.started_at,
                    )
                    .await;
                    "already_settled"
                }
                RetryClass::Retryable => {
                    let next_at = billing_retry_at(row.report_attempts);
                    let _ = SandboxRunRepo::mark_retryable(
                        pool,
                        &row.provider,
                        &row.sandbox_id,
                        row.started_at,
                        &error.to_string(),
                        next_at,
                    )
                    .await;
                    tracing::warn!(
                        sandbox = %row.sandbox_id,
                        attempts = row.report_attempts,
                        error = %error,
                        "沙箱用量上报失败，已按退避重试"
                    );
                    "retry"
                }
                RetryClass::Permanent => {
                    let _ = SandboxRunRepo::mark_rejected(
                        pool,
                        &row.provider,
                        &row.sandbox_id,
                        row.started_at,
                        &error.to_string(),
                    )
                    .await;
                    tracing::error!(
                        sandbox = %row.sandbox_id,
                        error = %error,
                        "沙箱用量上报被 Console 拒绝（不可重试），已 settled + error"
                    );
                    "rejected"
                }
            },
        };
        state.telemetry.billing_sandbox_report(outcome);
    }
    reschedule_billing(
        pool,
        SANDBOX_USAGE_REPORT_JOB,
        SANDBOX_USAGE_REPORT_INTERVAL,
    )
    .await
}

/// #231：重试一轮 settle_pending（release / charge 失败落下的队列）。
///
/// `payload` 是首次请求的完整 JSON，重试**不重新构造**请求；幂等键不变，
/// Console 侧不会重复扣。409 视为已结算，成功时把 `charged_credits` 记回队列。
async fn run_run_settlement(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let Some(billing) = state.billing.clone() else {
        return reschedule_billing(pool, RUN_SETTLEMENT_JOB, RUN_SETTLEMENT_INTERVAL).await;
    };
    // #231 review：同 `run_sandbox_usage_report`——认领失败仍要排下一轮，
    // 否则 jobs 重试耗尽后队列恢复也不再重试。
    let claimed =
        match RunSettlementRepo::claim_due(pool, RUN_SETTLEMENT_BATCH, BILLING_CLAIM_LEASE_SECONDS)
            .await
        {
            Ok(claimed) => claimed,
            Err(err) => {
                tracing::error!(error = %err, "认领待结算回合失败，本轮跳过（仍自排下一轮）");
                Vec::new()
            }
        };
    if !claimed.is_empty() {
        tracing::info!(count = claimed.len(), "回合结算重试：本轮认领");
    }
    for row in claimed {
        let outcome = settle_one(state, pool, billing.as_ref(), &row).await;
        state.telemetry.billing_settlement(outcome);
    }
    reschedule_billing(pool, RUN_SETTLEMENT_JOB, RUN_SETTLEMENT_INTERVAL).await
}

/// 一条待结算记录可能是 release（历史形状）或 charge（`{"kind":"charge",...}`）。
enum SettlementRequest {
    Release(RunReleaseRequest),
    Charge(ChargeRequest),
}

fn parse_settlement(payload: serde_json::Value) -> Result<SettlementRequest, serde_json::Error> {
    if payload.get("kind").and_then(serde_json::Value::as_str) == Some("charge") {
        serde_json::from_value(payload.get("request").cloned().unwrap_or_default())
            .map(SettlementRequest::Charge)
    } else {
        serde_json::from_value(payload).map(SettlementRequest::Release)
    }
}

async fn settle_one(
    state: &AppState,
    pool: &sqlx::PgPool,
    billing: &dyn roostbot_billing::BillingBackend,
    row: &RunSettlementRow,
) -> &'static str {
    let request = match parse_settlement(row.payload.clone()) {
        Ok(request) => request,
        Err(error) => {
            // payload 坏掉（迁移 / 手工改库）：留痕，不再无限重试。
            let _ = RunSettlementRepo::mark_rejected(pool, row.run_id, &error.to_string()).await;
            tracing::error!(
                run_id = %row.run_id,
                error = %error,
                "run_settlements.payload 非法，标记 settled + error"
            );
            return "rejected";
        }
    };
    let result = match &request {
        SettlementRequest::Release(request) => billing.release_run(request).await,
        SettlementRequest::Charge(request) => billing.charge_usage(request).await,
    };
    match result {
        Ok(receipt) => {
            match RunSettlementRepo::mark_settled(pool, row.run_id, receipt.charged_credits).await {
                Ok(true) => {}
                Ok(false) => {
                    // 行已经不是 pending（或 409 结算但无可回写金额的状态）：本地
                    // 没法再补写这笔回执，必须记错误，不能假装成功。
                    tracing::error!(
                        run_id = %row.run_id,
                        charged_credits = receipt.charged_credits.unwrap_or_default(),
                        "Console 已结算，但 run_settlements 行已不可回写（金额可能未落库）"
                    );
                    return "error";
                }
                Err(error) => {
                    tracing::error!(
                        run_id = %row.run_id,
                        error = %error,
                        "结算成功但回写 run_settlements 失败（租约过期后会再结算，幂等键防重复扣）"
                    );
                    return "error";
                }
            }
            record_pending_age(state, row);
            tracing::info!(
                run_id = %row.run_id,
                charged_credits = receipt.charged_credits.unwrap_or_default(),
                attempts = row.attempts,
                "settle_pending 重试成功"
            );
            "ok"
        }
        Err(error) => match classify_error(&error) {
            RetryClass::AlreadySettled => {
                if let Err(mark_error) =
                    RunSettlementRepo::mark_settled(pool, row.run_id, None).await
                {
                    tracing::error!(
                        run_id = %row.run_id,
                        error = %mark_error,
                        "409 已结算但回写 run_settlements 失败"
                    );
                }
                record_pending_age(state, row);
                "already_settled"
            }
            RetryClass::Retryable => {
                let next_at = billing_retry_at(row.attempts);
                let _ = RunSettlementRepo::mark_retryable(
                    pool,
                    row.run_id,
                    &error.to_string(),
                    next_at,
                )
                .await;
                tracing::warn!(
                    run_id = %row.run_id,
                    attempts = row.attempts,
                    error = %error,
                    "settle_pending 重试失败，继续退避"
                );
                "retry"
            }
            RetryClass::Permanent => {
                let _ =
                    RunSettlementRepo::mark_rejected(pool, row.run_id, &error.to_string()).await;
                tracing::error!(
                    run_id = %row.run_id,
                    error = %error,
                    "settle_pending 被 Console 拒绝（不可重试），已 settled + error"
                );
                "rejected"
            }
        },
    }
}

fn record_pending_age(state: &AppState, row: &RunSettlementRow) {
    let pending_seconds = millis_to_seconds((Utc::now() - row.created_at).num_milliseconds());
    state
        .telemetry
        .billing_settlement_pending_age(pending_seconds);
}

/// 毫秒 → 秒；负值夹到 0（时钟回拨不记负用量）。
#[allow(clippy::cast_precision_loss)] // 毫秒数在 f64 精确范围内（与 claim_latency 同口径）
fn millis_to_seconds(millis: i64) -> f64 {
    millis.max(0) as f64 / 1_000.0
}

/// 沙箱行 → Console 请求。纯函数，单测覆盖秒数夹取与幂等键。
///
/// 幂等键按**区间**（`started_at`）区分：同一个 provider 沙箱 resume 后是新的
/// 一段用量，不能被上一段的键吞掉。
fn sandbox_usage_request(row: &SandboxRunRow) -> SandboxUsageRequest {
    let seconds = millis_to_seconds((row.ended_at - row.started_at).num_milliseconds());
    SandboxUsageRequest {
        idempotency_key: sandbox_usage_key(
            &row.provider,
            &row.sandbox_id,
            row.started_at.timestamp_millis(),
        ),
        user_id: row.user_id.clone(),
        provider: row.provider.clone(),
        sandbox_id: row.sandbox_id.clone(),
        resources: SandboxResources {
            cpu: row.cpu,
            memory_gb: row.memory_gb,
            disk_gb: u32::try_from(row.disk_gb).unwrap_or(0),
        },
        seconds,
        tier: Some(row.tier.clone()),
        started_at: row
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ended_at: row
            .ended_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }
}

/// 可重试失败的下次时刻：5s 起步翻倍，封顶 5 分钟。
///
/// `attempts` 是 claim 时的计数（已 +1）；夹到 1..=6，避免移位溢出。
fn billing_retry_at(attempts: i32) -> chrono::DateTime<Utc> {
    let exponent = u32::try_from(attempts.clamp(1, 6)).unwrap_or(1);
    let delay = 5_i64
        .checked_shl(exponent)
        .unwrap_or(BILLING_MAX_BACKOFF_SECONDS)
        .min(BILLING_MAX_BACKOFF_SECONDS);
    Utc::now() + TimeDelta::seconds(delay)
}

/// 自排下一轮账单任务。失败才返回 `Err`（交给 `JobRepo::fail` 退避重试）。
async fn reschedule_billing(
    pool: &sqlx::PgPool,
    kind: &str,
    interval: TimeDelta,
) -> Result<(), String> {
    roostbot_db::JobRepo::enqueue(
        pool,
        kind,
        &serde_json::json!({}),
        Some(Utc::now() + interval),
    )
    .await
    .map(|_| ())
    .map_err(|err| format!("自排下一次 {kind} 失败: {err}"))
}

/// JSON 日志 + 可选 OTel 层（实现与 API 共用 `roostbot-telemetry`）。
fn init_tracing(filter: &str, telemetry: &roostbot_telemetry_otlp::TelemetryGuard) {
    roostbot_telemetry_otlp::init_tracing(filter, telemetry);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use roostbot_core::{Env, IntegrationSettings, Settings};

    use super::{
        AppState, billing_retry_at, gateway_config, reap_and_reschedule, sandbox_usage_request,
        with_gateway,
    };

    /// claim latency 口径：`run_at → 认领时刻` 的秒数；时钟回拨不记负值。
    #[test]
    fn claim_latency_is_seconds_since_run_at_and_never_negative() {
        let run_at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("合法时间");
        let claimed = run_at + chrono::TimeDelta::milliseconds(1_500);
        // 浮点比较按容差（clippy::float_cmp 不接受 assert_eq!(f64, …)）。
        let seconds = super::claim_latency_seconds(run_at, claimed);
        assert!((seconds - 1.5).abs() < 1e-9, "期望 1.5s，实际 {seconds}");
        // 认领早于 run_at（时钟回拨 / 理论边界）：记 0，直方图不出现负值。
        let negative = super::claim_latency_seconds(claimed, run_at);
        assert!(
            negative.abs() < f64::EPSILON,
            "负延迟必须夹到 0，实际 {negative}"
        );
        // 立刻认领：0 秒（不是 NaN / 负）。
        let immediate = super::claim_latency_seconds(run_at, run_at);
        assert!(
            immediate.abs() < f64::EPSILON,
            "立刻认领必须是 0，实际 {immediate}"
        );
    }

    /// #231：可重试失败的下次时刻有界（5s 起步翻倍，封顶 5 分钟）。
    #[test]
    fn billing_retry_backoff_is_bounded() {
        let now = chrono::Utc::now();
        let first = (billing_retry_at(1) - now).num_seconds();
        let later = (billing_retry_at(3) - now).num_seconds();
        assert!((5..=10).contains(&first), "第一次退避应在 5–10s：{first}");
        assert!(later > first, "退避必须增长：{first} -> {later}");
        let capped = (billing_retry_at(100) - now).num_seconds();
        assert!(
            capped <= super::BILLING_MAX_BACKOFF_SECONDS + 1,
            "退避必须封顶：{capped}"
        );
    }

    /// #231：沙箱请求的幂等键按运行区间稳定，秒数不因负区间变负。
    #[test]
    fn sandbox_usage_request_uses_the_stable_idempotency_key() {
        let started_at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("合法时间");
        let row = roostbot_db::SandboxRunRow {
            sandbox_id: "sb-1".to_owned(),
            user_id: "user-1".to_owned(),
            provider: "docker".to_owned(),
            cpu: 2.0,
            memory_gb: 4.0,
            disk_gb: 10,
            started_at,
            ended_at: started_at + chrono::TimeDelta::seconds(60),
            tier: "standard".to_owned(),
            reported_at: None,
            report_error: None,
            report_attempts: 1,
            next_report_at: started_at,
            report_lease_until: None,
        };
        let request = sandbox_usage_request(&row);
        assert_eq!(
            request.idempotency_key,
            "roostbot:docker:sb-1:1700000000000"
        );
        assert!((request.seconds - 60.0).abs() < f64::EPSILON);

        // 时钟回拨 / 结束早于开始：秒数夹到 0，不记负用量。
        let backwards = roostbot_db::SandboxRunRow {
            ended_at: started_at - chrono::TimeDelta::seconds(30),
            ..row
        };
        assert!(sandbox_usage_request(&backwards).seconds.abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn cleanup_failure_still_schedules_the_next_run() {
        let calls = AtomicUsize::new(0);
        let result = reap_and_reschedule(Err("db down".to_owned()), async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(
            result.is_ok(),
            "清扫失败必须仍返回 Ok，否则五次后 run_reaper 进 dead"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "失败也要自排恰好一次");
    }

    #[tokio::test]
    async fn successful_cleanup_schedules_one_successor() {
        let calls = AtomicUsize::new(0);
        let result = reap_and_reschedule(Ok(2), async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "成功路径只留一条后继");
    }

    #[tokio::test]
    async fn enqueue_failure_is_returned_for_the_current_job() {
        let result = reap_and_reschedule(Err("db down".to_owned()), async {
            Err("自排下一次 runs 清扫失败: connection refused".to_owned())
        })
        .await;
        assert_eq!(
            result,
            Err("自排下一次 runs 清扫失败: connection refused".to_owned()),
            "自排失败才交给 JobRepo::fail 退避；清扫错误不能盖住它"
        );
    }

    // ---------------------------------------------------------------- 网关接线

    /// `build()` 会按 `settings.env` 初始化 vault 加密；测试只关心网关接线，
    /// 所以状态本身用 dev（不要求 `ROOSTBOT_VAULT_KEY`），部署环境单独传给
    /// `gateway_config`。
    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join("roostbot-worker-test"),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: IntegrationSettings::default(),
        }
    }

    /// #126：worker 的 `AppState` 必须带上 grant issuer。
    ///
    /// 没有它，`automation_fire` / 唤醒起的回合会走进程内 vault 发布（dev）
    /// 或 503 `gateway_unconfigured`（非 dev）——与「worker 走同一条 grant 申请」
    /// 不符。这里断言的是**生产接线函数**（`with_gateway`）的结果，不是 builder 本身。
    #[test]
    fn worker_state_carries_the_gateway_issuer() {
        let gateway = gateway_config(Some("http://127.0.0.1:8001"), Some("svc-token"), Env::Prod)
            .expect("完整配置应通过")
            .expect("URL 与令牌都有值时必须构造 issuer");
        let state = with_gateway(AppState::builder(settings(), None), Some(gateway)).build();
        assert!(
            state.grants.is_some(),
            "worker 的状态必须带 grant issuer，否则起回合不走网关"
        );
    }

    /// 非 dev 缺 `ROOSTBOT_GATEWAY_URL` = 启动失败（与 `apps/server` 同一语义）。
    #[test]
    fn non_dev_without_gateway_url_fails_to_start() {
        let err = gateway_config(None, None, Env::Prod).expect_err("非 dev 必须构造失败");
        assert!(
            err.to_string().contains("ROOSTBOT_GATEWAY_URL"),
            "错误信息要点名缺的变量：{err}"
        );
        // 空白 URL 等同于没配：不因为一个空字符串绕过启动检查。
        assert!(gateway_config(Some("  "), Some("svc-token"), Env::Staging).is_err());
    }

    /// 只配 URL 没配服务令牌 = 配置错误（不静默不带令牌去调网关）。
    #[test]
    fn gateway_url_without_service_token_is_rejected() {
        for env in [Env::Dev, Env::Prod] {
            let err = gateway_config(Some("http://gw:8001"), None, env)
                .expect_err("URL 有值而令牌为空必须失败");
            assert!(
                err.to_string().contains("ROOSTBOT_SERVICE_TOKEN"),
                "错误信息要点名缺的令牌：{err}"
            );
        }
    }

    /// dev 缺网关不是错误：本地开发 / 契约测试不必先起一个网关进程。
    #[test]
    fn dev_without_gateway_keeps_in_process_vault() {
        let gateway = gateway_config(None, None, Env::Dev).expect("dev 允许不配网关");
        assert!(gateway.is_none());
        let state = with_gateway(AppState::builder(settings(), None), gateway).build();
        assert!(state.grants.is_none(), "没有配置就不该凭空造一个 issuer");
    }
}

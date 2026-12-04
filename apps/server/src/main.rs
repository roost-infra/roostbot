//! 服务入口。
//!
//! 启动顺序是固定的：配置 → 日志 → 数据库（可缺省）→ 迁移 → 路由 → 监听。
//! 任何一步失败都必须**快速失败**，不要带着半初始化状态对外服务。

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use roostbot_api::{AppState, V2SecretBox};
use roostbot_core::{Integrations, Settings};
use roostbot_sandbox::{ProviderRegistry, SandboxSettings};
use roostbot_telemetry_otlp::{TelemetryConfig, TelemetryGuard};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 导出已实现的路由清单，供 contract 校验脚本使用；不启动服务。
    if std::env::args().any(|arg| arg == "--dump-routes") {
        let routes: Vec<serde_json::Value> = roostbot_api::contract::declared()
            .into_iter()
            .map(|(method, path)| serde_json::json!({ "method": method, "path": path }))
            .collect();
        println!("{}", serde_json::to_string_pretty(&routes)?);
        return Ok(());
    }

    let _ = dotenvy::dotenv();

    let settings = Settings::from_env().context("读取配置失败")?;
    // vault 加密：非 dev 环境没有 `ROOSTBOT_VAULT_KEY` 就**启动失败**（fail closed），
    // dev 缺省时用固定 dev 密钥 + WARN（见 `roostbot_api::secrets`）。
    let secrets = V2SecretBox::from_env(settings.env)
        .context("初始化 vault 加密失败（ROOSTBOT_VAULT_KEY）")?;
    // 网关（ADR 0023）：授权、权限与 vault 的主。非 dev 必须配置——没有网关就
    // 没有 grant，起回合一律 503，所以干脆启动失败。只配了 URL 没配服务令牌
    // 同样是配置错误（`from_env` 会拒绝）。
    let gateway = roostbot_api::gateway::HttpGrantIssuer::from_env()
        .context("解析 ROOSTBOT_GATEWAY_URL / ROOSTBOT_SERVICE_TOKEN 失败")?;
    if gateway.is_none() && !settings.env.is_dev() {
        anyhow::bail!("非 dev 环境必须配置 ROOSTBOT_GATEWAY_URL（起回合需要网关签发 grant）");
    }
    if let Some(issuer) = &gateway {
        tracing::info!(
            base_url = issuer.base_url(),
            "网关已配置：起回合时申请短时 grant"
        );
    } else {
        tracing::warn!(
            "未配置 ROOSTBOT_GATEWAY_URL（dev）：起回合用进程内 vault 发布，不签发 grant"
        );
    }

    // 外部集成配置（计费转发地址 / 市场静态清单）单独校验：写错了启动就失败，
    // 而不是等到第一次查计费才 503。
    let integrations = Integrations::from_env().context("读取集成配置失败")?;
    // 审批动作分类（`ROOSTBOT_GUARDED_ACTIONS`）：非法值 = 启动失败。
    // 不静默回退——运维会以为某类动作仍然弹卡，实际却没有。
    roostbot_api::bot_resolver::guarded_actions_from_env()
        .map_err(anyhow::Error::msg)
        .context("解析 ROOSTBOT_GUARDED_ACTIONS 失败")?;
    // 浏览器能力：`ROOSTBOT_BROWSER_MCP_URL` 解析与校验。写错 = 启动失败
    // （不静默回退成"能力关闭"，否则运维会以为浏览器开着，实际每次调用都没有
    // 端点）。**注册到工具面是另一个开关**：`features.browser` 或
    // `ROOSTBOT_BROWSER_ENABLED=1`（见 `browser::browser_mcp_entry`）。
    let browser_mcp = roostbot_api::browser_mcp::browser_mcp_config_from_env()
        .context("解析 ROOSTBOT_BROWSER_MCP_URL 失败")?;
    if let Some(config) = &browser_mcp {
        tracing::info!(
            endpoint = config.endpoint(),
            "浏览器 MCP 端点已校验；是否接进工具面看 features.browser / ROOSTBOT_BROWSER_ENABLED"
        );
    } else {
        tracing::info!("未配置 ROOSTBOT_BROWSER_MCP_URL：浏览器能力关闭");
    }
    // telemetry 必须在任何指标打点与 subscribers 之前初始化：
    // 未配置（两个出口都没设）时是 no-op，不会绑端口、也不会 panic。
    let telemetry = roostbot_telemetry_otlp::init(&TelemetryConfig::from_env("roostbot-api"))
        .context("初始化 telemetry 失败")?;
    init_tracing(&settings.log_filter, &telemetry);

    tracing::info!(
        env = settings.env.as_str(),
        addr = %settings.addr,
        version = env!("CARGO_PKG_VERSION"),
        "roostbot 启动中"
    );

    let db = if settings.database_url.clone().is_some() {
        let pool = roostbot_db::connect(&settings)
            .await
            .context("连接数据库失败")?;
        roostbot_db::migrate(&pool).await.context("迁移失败")?;
        tracing::info!("数据库就绪");
        Some(pool)
    } else {
        if settings.env.is_dev() {
            tracing::warn!("未配置 DATABASE_URL：以无数据库模式启动（仅 /health 与演示 SSE 可用）");
        }
        None
    };

    // 沙箱 provider 在启动时构造：配置写错（未知 provider / daytona 缺 key）
    // 必须快速失败，不能回退到 docker 让第一次开机器才发现（批次 10 的约定）。
    let sandbox_settings = SandboxSettings::from_env();
    // `ROOSTBOT_SANDBOX_PROVIDER=` 空白 = 这个部署没有执行面（纯对话/本地开发）。
    let sandbox = if sandbox_settings.provider == roostbot_sandbox::NO_PROVIDER {
        tracing::info!(
            "未配置执行面（ROOSTBOT_SANDBOX_PROVIDER 空白）：不注册 run_command/execute_code"
        );
        None
    } else {
        Some(
            ProviderRegistry::from_settings(&sandbox_settings)
                .context("构造 sandbox provider 失败")?
                // 沙箱侧 span / 指标（`sandbox.exec`、acquire/leases/errors）：
                // registry 是生产执行面的门面，instrument 只包这一层。
                .with_telemetry(telemetry.telemetry()),
        )
    };
    // 帧总线：按配置选实现（memory / redis / nats）。连不上就快速失败——
    // 绝不让第一帧才发现，否则 SSE 会在中途悄悄收不到东西。
    let frames = roostbot_api::runs::Runs::from_settings(
        &roostbot_api::frame_bus::FramesSettings::from_env().context("解析帧总线配置失败")?,
    )
    .await
    .context("构造帧总线失败")?;
    tracing::info!("帧总线就绪");
    // 模型清单（issue #187）：**坏清单 = 启动失败**。`fallbacks` 指向不存在的
    // 模型这种错误，只有等到主模型 429 的那一刻才会被走到——那时运维早已不在
    // 现场。所以这里用严格加载：清单无效就 `bail!`，不静默降级成 echo。
    // 文件缺失 / 为空仍然回退进程内 echo（零配置开发）。
    let catalog = Arc::new(
        roostbot_api::catalog::ModelCatalog::load_strict()
            .context("加载模型清单失败（models.json）")?,
    );
    let roles = catalog.role_defaults();
    tracing::info!(
        default = %roles.default_model,
        background = %roles.background_model,
        compaction = %roles.compaction_model,
        fetch = %roles.fetch_model,
        fallback = ?roles.fallback_models,
        "模型清单就绪（含角色与降级链）"
    );
    let mut builder = AppState::builder(settings.clone(), db.clone())
        .with_telemetry(telemetry.telemetry())
        .with_frames(frames)
        .with_secret_box(Arc::new(secrets))
        .with_config_integrations(Arc::new(integrations))
        .with_catalog(catalog);
    if let Some(issuer) = gateway {
        builder = builder.with_grant_issuer(Arc::new(issuer));
    }
    // #231：配置了 Console 才启用 release / 沙箱上报 / charge；未配置保持惰性。
    let billing =
        roostbot_billing::ConsoleClient::from_env().context("读取 Console 计费配置失败")?;
    if billing.is_configured() {
        builder = builder.with_billing_backend(Arc::new(billing));
    }
    builder = match sandbox {
        Some(registry) => builder.with_sandbox_provider(Arc::new(registry)),
        None => builder.without_sandbox_provider(),
    };
    // 把启动时校验过的端点交给状态（避免 `build()` 再读一次环境变量）。
    if let Some(config) = browser_mcp {
        builder = builder.with_browser_mcp_config(config);
    }
    // 浏览器出口代理：配了两个 `ROOSTBOT_BROWSER_EGRESS_PROXY_*` 才起；只配一个
    // = 启动失败（不静默降级成"没有代理"）。起来之后沙箱 Chromium 的
    // `--proxy-server` 指向它（见 `browser.rs` 的 `start_mcp`），拒绝进同一张
    // 审计表。
    if let Some(started) = roostbot_api::browser_egress::start_from_env()
        .await
        .context("启动浏览器出口代理失败")?
    {
        tracing::info!(
            addr = %started.local_addr,
            "浏览器出口代理已启动（沙箱 Chromium 的 --proxy-server 指向它）"
        );
        builder = builder.with_browser_egress(Arc::new(started.egress));
    }
    let mut state = builder.build();
    // issue #60 的一次性数据修复（幂等）：早于本轮修复安装的 Bot 行里可能还是
    // dsalpha 旧工具名。修失败只告警——旧名最多让那个 Bot 的工具面偏窄，
    // 不该让整个服务起不来。
    match roostbot_api::bot_tool_names::repair_installed_bots(&state).await {
        Ok(report) if report.updated > 0 => tracing::info!(
            scanned = report.scanned,
            updated = report.updated,
            dropped = report.dropped,
            fallback_all = report.fallback_all,
            "已修复 Bot 的旧工具名"
        ),
        Ok(_) => tracing::debug!("没有需要修复的 Bot 工具名"),
        Err(err) => tracing::warn!(error = %err, "修复 Bot 旧工具名失败（不拦启动）"),
    }
    // 行情实时推送（`ROOSTBOT_MARKET_WS=1`）：连 Redis 是异步的，所以在 `build()`
    // 之后注入。**连不上只降级**（`None` → `/ws/...` 回 503，HTTP 轮询照常），
    // 不像帧总线那样启动失败——推送是可选加速，不是行情读接口的一部分。
    let market_stream =
        roostbot_market_stream::MarketStream::from_env(state.market_provider.clone())
            .await
            .context("初始化行情实时推送失败（ROOSTBOT_MARKET_WS_* 配置非法）")?;
    if let Some(stream) = &market_stream {
        stream.start();
    }
    state.market_stream = market_stream;
    // 崩溃恢复（issue #55）：进程在回合中途死掉留下的 `running` 行，靠租约判定
    // 谁有资格收口。启动时先扫一次，让"重启后线程立刻能起回合"；之后由 worker 的
    // `run_reaper` 每 60 秒扫一次（数据库是唯一调度器，多副本重复扫是幂等的）。
    // 没有数据库（无库模式）时存储实现直接返回空表。
    let lease = roostbot_api::run_lease::RunLease::from_env();
    match roostbot_api::run_lease::reap_stale_now(&state, lease.lease()).await {
        Ok(reaped) if !reaped.is_empty() => {
            tracing::warn!(count = reaped.len(), "启动清扫：收口心跳过期的 running run");
        }
        Ok(_) => {}
        Err(err) => tracing::error!(error = %err, "启动清扫 runs 失败（不阻拦启动）"),
    }
    // issue #81：清扫可能刚把一个子 run 收口，等待它的父回合因此可唤醒。
    // 没有 worker 的部署（纯 API）靠这里 + 同进程 watcher + park 定时器。
    match roostbot_api::run_waits::wake_ready_now(&state, "api-startup").await {
        Ok(0) => {}
        Ok(woken) => tracing::info!(woken, "启动唤醒：已续跑等待子代理的父回合"),
        Err(err) => tracing::error!(error = %err, "启动唤醒 run_waits 失败（不阻拦启动）"),
    }
    // API 侧兜底清扫：worker 的 run_reaper 用 15 分钟租约，纯 API 部署没有
    // worker，而且 server 重启后旧 run 可能刚好在启动那一刻还有新鲜心跳。
    // 每 60 秒用 120 秒租约再扫一次：正常心跳间隔 30 秒，120 秒没有心跳的
    // running run 才收口；这样重启/崩溃后线程最多卡两分钟，而不是 15 分钟。
    // 条件 UPDATE 幂等，多副本同时扫也不会重复收口。
    let reaper_state = state.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match roostbot_api::run_lease::reap_stale_now(
                &reaper_state,
                roostbot_api::run_lease::RunLease::new(120, 30).lease(),
            )
            .await
            {
                Ok(reaped) if !reaped.is_empty() => {
                    tracing::warn!(
                        count = reaped.len(),
                        "API 兜底清扫：收口无心跳的 running run"
                    );
                }
                Ok(_) => {}
                Err(err) => tracing::error!(error = %err, "API 兜底清扫 runs 失败（下轮重试）"),
            }
        }
    });
    // DB 指标（jobs / approvals / inbox / 连接池）每 15s 采样一次；
    // 未配置 telemetry 或没有数据库时立即返回。
    roostbot_api::telemetry_sampler::spawn(&state);
    // 领域 pack：控制面只认 `ToolPack` trait，具体 pack 在这里装配。
    // 网关实现要读 `AppState`（代理层转发 / SEC 抓取），所以顺序是"先建状态、再装 pack"。
    let finance = roostbot_finance_tools::pack::FinanceToolPack::unavailable()
        .with_sec(roostbot_api::sec_tools::gateway(&state));
    let finance = match roostbot_api::market_tools::gateway(&state) {
        Some(gateway) => finance.with_market(gateway),
        None => finance,
    };
    state.install_tool_packs(vec![std::sync::Arc::new(finance)]);
    // 指标层在装配根挂：它是 D 面（axum RED 中间件），控制面不该依赖导出器。
    // `Router::layer` 只包已匹配的路由，所以中间件一定拿得到 `MatchedPath`
    // （route 模板）；未匹配的 404 不进这里，不产生 label 基数。
    let telemetry_handle = state.telemetry.clone();
    let app = roostbot_api::router(state).layer(axum::middleware::from_fn_with_state(
        telemetry_handle,
        roostbot_telemetry_otlp::http::track,
    ));

    let addr: SocketAddr = settings
        .addr
        .parse()
        .context("ROOSTBOT_ADDR 不是合法地址")?;
    let listener = TcpListener::bind(addr).await.context("绑定端口失败")?;
    tracing::info!(%addr, "开始监听");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("服务异常退出")?;

    if let Some(pool) = db {
        pool.close().await;
    }
    // flush 最后一批 span；失败只记日志（退出码不该被可观测性拖成非零）。
    if let Err(err) = telemetry.shutdown() {
        tracing::warn!(error = %err, "telemetry 关停失败");
    }
    tracing::info!("已退出");
    Ok(())
}

/// JSON 日志（stdout，Promtail 采集）+ 可选的 OTel 层。
///
/// 实现在 `roostbot-telemetry`：未配置 trace 时与原来的 `fmt().json()` 等价。
fn init_tracing(filter: &str, telemetry: &TelemetryGuard) {
    roostbot_telemetry_otlp::init_tracing(filter, telemetry);
}

/// Ctrl-C 或 SIGTERM 时开始优雅关停：停止接受新连接，等在途请求结束。
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("注册 Ctrl-C 失败");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("注册 SIGTERM 失败")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => tracing::info!("收到 Ctrl-C，开始关停"),
        () = terminate => tracing::info!("收到 SIGTERM，开始关停"),
    }
}

//! 网关进程入口（ADR 0023）。
//!
//! 启动顺序与 api 一致：配置 → 日志 + telemetry → 数据库（可缺省）→ 状态 → 路由 → 监听。
//! 任何一步失败都**快速失败**：网关是权威，半个配置的网关比没有网关更危险。
//!
//! **不跑迁移**：`migrations/` 的所有权在 api 的发布流程（ADR 0012）。网关只读
//! `user_vault_secrets`、`bots`、`workspaces`、MCP server 行，不写这些表。

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use roostbot_core::Settings;
use roostbot_grant::GrantSigner;
use roostbot_store::{
    BotStore, McpStore, MemoryBotStore, MemoryMcpStore, MemoryUserMcpStore, MemoryWorkspaceStore,
    PgBotStore, PgMcpStore, PgUserMcpStore, PgWorkspaceStore, UserMcpStore, WorkspaceStore,
};
use roostbot_telemetry_otlp::TelemetryConfig;
use roostbot_vault::V2SecretBox;
use tokio::net::TcpListener;

use roostbot_gateway::state::{GatewayConfig, GatewayState};

/// 启动时构造的四类存储；用具名别名避免 tuple 触发 `type_complexity`。
type GatewayStores = (
    Arc<dyn McpStore>,
    Arc<dyn UserMcpStore>,
    Arc<dyn BotStore>,
    Arc<dyn WorkspaceStore>,
);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    let settings = Settings::from_env().context("读取配置失败")?;
    // telemetry 必须在任何打点之前初始化；两个出口（OTLP /metrics）都没配时是
    // no-op，不会绑端口，也不会 panic。service.name = roostbot-gateway，默认
    // 指标端口 9094（见 docs/design/observability.md）。
    let telemetry = roostbot_telemetry_otlp::init(&TelemetryConfig::from_env("roostbot-gateway"))
        .context("初始化 telemetry 失败")?;
    roostbot_telemetry_otlp::init_tracing(&settings.log_filter, &telemetry);
    tracing::info!(
        env = settings.env.as_str(),
        version = env!("CARGO_PKG_VERSION"),
        "roostbot-gateway 启动中"
    );

    // 签名密钥与 vault 密钥都用同一套策略：非 dev 缺失 = 启动失败。
    let signer = GrantSigner::from_env(settings.env).context("初始化 grant 签名密钥失败")?;
    let secrets = V2SecretBox::from_env(settings.env)
        .context("初始化 vault 加密失败（ROOSTBOT_VAULT_KEY）")?;
    let config = GatewayConfig::from_env(settings.env).context("解析网关配置失败")?;

    let db = if settings.database_url.is_some() {
        let pool = roostbot_db::connect(&settings)
            .await
            .context("连接数据库失败")?;
        tracing::info!("数据库就绪（迁移由 api 执行）");
        Some(pool)
    } else {
        if !settings.env.is_dev() {
            anyhow::bail!("非 dev 环境必须配置 DATABASE_URL");
        }
        tracing::warn!("未配置 DATABASE_URL：网关以内存存储启动（仅本机开发）");
        None
    };

    let (mcp, mcp_user, bots, workspaces): GatewayStores = match db.clone() {
        Some(pool) => (
            Arc::new(PgMcpStore::new(pool.clone())),
            Arc::new(PgUserMcpStore::new(pool.clone())),
            Arc::new(PgBotStore::new(pool.clone())),
            Arc::new(PgWorkspaceStore::new(pool)),
        ),
        None => (
            Arc::new(MemoryMcpStore::new()),
            Arc::new(MemoryUserMcpStore::new()),
            Arc::new(MemoryBotStore::new()),
            Arc::new(MemoryWorkspaceStore::new()),
        ),
    };

    let state = GatewayState {
        mcp,
        mcp_user,
        bots,
        workspaces,
        secrets: Arc::new(secrets),
        signer,
        config: Arc::new(config),
        telemetry: telemetry.telemetry(),
    };
    let app = roostbot_gateway::routes::router(state);

    // 默认只监听回环：网关是内网服务，不对外暴露。
    let addr: SocketAddr = std::env::var("ROOSTBOT_GATEWAY_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8001".to_owned())
        .parse()
        .context("ROOSTBOT_GATEWAY_ADDR 不是合法地址")?;
    let listener = TcpListener::bind(addr).await.context("绑定端口失败")?;
    tracing::info!(%addr, "开始监听");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("服务异常退出")?;

    if let Some(pool) = db {
        pool.close().await;
    }
    // flush 最后一批 span / 指标；失败只说明"最后一批可能没送出去"，不影响退出码。
    if let Err(err) = telemetry.shutdown() {
        tracing::warn!(error = %err, "telemetry 关停失败");
    }
    tracing::info!("已退出");
    Ok(())
}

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
